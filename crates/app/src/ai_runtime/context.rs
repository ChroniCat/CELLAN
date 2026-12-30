//! Append-only session transcript, Prompt Cache prefix invariance guard,
//! token-aware semantic compaction, and unbounded-round loop protection.
//!
//! Owned by Wave-2 worker `runtime-core`.
//!
//! Key invariants:
//! - Static `system_prompt` and static `tools` definitions are frozen at
//!   session construction and verified via SHA-256 prefix fingerprinting
//!   ([`PromptCacheGuard`]).
//! - Dynamic environment deltas (active sheet, selection, mount manifest,
//!   active skill catalog/reminders, loop nudges) are appended strictly as
//!   trailing [`AgentItem::EnvironmentContext`] items, never mutating earlier
//!   messages.
//! - Token budgeting drives proactive & reactive compaction:
//!   1. Provider-native compaction via [`ModelProvider::compact`] (e.g.
//!      `/responses/compact`);
//!   2. Model-driven semantic summarization via [`ModelProvider::stream_round`]
//!      preserving verified column mappings, delivered export files, unresolved
//!      discrepancies, and the active user goal;
//!   3. Deterministic structural fallback that preserves every
//!      `ToolCall` <-> `ToolOutput` pairing.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use serde_json::Value as JsonValue;
use sha2::{Digest, Sha256};

use super::protocol::{
    AgentItem, CompactionMode, ExportedFileRecord, ImageAttachment, ItemId, ModelProviderConfig,
    TokenUsage, TurnId, WorkbookRevision,
};
use super::traits::{
    CancelToken, CompactionRequest, CompactionResponse, ModelProvider, ProviderEvent,
    ProviderRequest, ProviderToolCall, ToolDefinition, WorkbookEnvSnapshot,
};

// ============================================================================
// Canonical Hashing & Fingerprinting Helpers
// ============================================================================

/// Top-level timing metadata keys ignored when fingerprinting tool outputs so
/// wall-clock jitter never masks an identical stuck loop, while preserving any
/// user data named `elapsed_ms` nested inside `"value"`.
const TOP_LEVEL_VOLATILE_OBS_KEYS: &[&str] = &[
    "elapsed_ms",
    "host_elapsed_ms",
    "timestamp_ms",
    "duration_ms",
];

fn update_canonical_json(value: &JsonValue, hasher: &mut Sha256, skip_top_level_volatile: bool) {
    match value {
        JsonValue::Null => hasher.update([0_u8]),
        JsonValue::Bool(b) => {
            hasher.update([1_u8, u8::from(*b)]);
        }
        JsonValue::Number(n) => {
            hasher.update([2_u8]);
            let repr = n.to_string();
            hasher.update((repr.len() as u64).to_le_bytes());
            hasher.update(repr.as_bytes());
        }
        JsonValue::String(s) => {
            hasher.update([3_u8]);
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
        }
        JsonValue::Array(elems) => {
            hasher.update([4_u8]);
            hasher.update((elems.len() as u64).to_le_bytes());
            for elem in elems {
                update_canonical_json(elem, hasher, false);
            }
        }
        JsonValue::Object(map) => {
            hasher.update([5_u8]);
            let mut keys: Vec<&str> = map
                .keys()
                .map(String::as_str)
                .filter(|k| !skip_top_level_volatile || !TOP_LEVEL_VOLATILE_OBS_KEYS.contains(k))
                .collect();
            keys.sort_unstable();
            hasher.update((keys.len() as u64).to_le_bytes());
            for key in keys {
                hasher.update((key.len() as u64).to_le_bytes());
                hasher.update(key.as_bytes());
                update_canonical_json(&map[key], hasher, false);
            }
        }
    }
}

fn digest_u64(hasher: Sha256) -> u64 {
    let bytes = hasher.finalize();
    let mut head = [0_u8; 8];
    head.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(head)
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// Computes a deterministic 64-bit hash for any JSON value with sorted object keys.
#[must_use]
pub fn hash_canonical_json_value(value: &JsonValue) -> u64 {
    let mut hasher = Sha256::new();
    update_canonical_json(value, &mut hasher, false);
    digest_u64(hasher)
}

/// Computes a deterministic 64-bit signature for a batch of tool calls
/// (ignoring ephemeral `call_id`s so identical repeated invocations match).
#[must_use]
pub fn hash_tool_batch(calls: &[ProviderToolCall]) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update((calls.len() as u64).to_le_bytes());
    for call in calls {
        hasher.update((call.name.len() as u64).to_le_bytes());
        hasher.update(call.name.as_bytes());
        update_canonical_json(&call.arguments, &mut hasher, false);
    }
    digest_u64(hasher)
}

/// Computes a deterministic 64-bit signature for one tool observation, stripping
/// only top-level timing metadata (`elapsed_ms`, `host_elapsed_ms`, etc.).
#[must_use]
pub fn hash_single_observation(ok: bool, output: &JsonValue) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update([u8::from(ok)]);
    update_canonical_json(output, &mut hasher, true);
    digest_u64(hasher)
}

/// Computes a combined deterministic 64-bit signature for a batch of tool
/// observations `(ok, output)`.
#[must_use]
pub fn hash_tool_observations(observations: &[(bool, &JsonValue)]) -> u64 {
    let mut hasher = Sha256::new();
    hasher.update((observations.len() as u64).to_le_bytes());
    for (idx, (ok, output)) in observations.iter().enumerate() {
        hasher.update((idx as u64).to_le_bytes());
        hasher.update([u8::from(*ok)]);
        update_canonical_json(output, &mut hasher, true);
    }
    digest_u64(hasher)
}

fn hash_tool_definitions(tools: &[ToolDefinition]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((tools.len() as u64).to_le_bytes());
    for def in tools {
        hasher.update((def.name.len() as u64).to_le_bytes());
        hasher.update(def.name.as_bytes());
        hasher.update((def.description.len() as u64).to_le_bytes());
        hasher.update(def.description.as_bytes());
        hasher.update([u8::from(def.strict)]);
        update_canonical_json(&def.parameters, &mut hasher, false);
    }
    hex::encode(hasher.finalize())
}

/// Built together under a single registry read lock. Immutable for the lifetime
/// of a request, including fallback attempts and context compaction.
#[derive(Debug)]
pub(super) struct ToolSnapshot {
    pub(super) definitions: Arc<[ToolDefinition]>,
    pub(super) tokens: usize,
    hash: String,
}

impl ToolSnapshot {
    pub(super) fn new(definitions: Arc<[ToolDefinition]>) -> Self {
        Self {
            tokens: ContextManager::estimate_tool_tokens(&definitions),
            hash: hash_tool_definitions(&definitions),
            definitions,
        }
    }
}

// Track actual item work in tests without coupling parallel test threads.
#[cfg(test)]
thread_local! {
    static ITEM_VISITS: std::cell::Cell<(usize, usize)> = const { std::cell::Cell::new((0, 0)) };
}

fn hash_agent_item(item: &AgentItem) -> String {
    #[cfg(test)]
    ITEM_VISITS.with(|v| v.set((v.get().0, v.get().1 + 1)));
    let mut hasher = Sha256::new();
    match serde_json::to_value(item) {
        Ok(val) => update_canonical_json(&val, &mut hasher, false),
        Err(_) => {
            let fallback = format!("{item:?}");
            hasher.update(fallback.as_bytes());
        }
    }
    hex::encode(hasher.finalize())
}

fn hash_item_prefix(item_hashes: &[String]) -> String {
    let mut hasher = Sha256::new();
    hasher.update((item_hashes.len() as u64).to_le_bytes());
    for h in item_hashes {
        hasher.update(h.as_bytes());
        hasher.update([0_u8]);
    }
    hex::encode(hasher.finalize())
}

// ============================================================================
// PromptCacheGuard
// ============================================================================

/// Cumulative telemetry counters recorded by [`PromptCacheGuard`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PromptCacheTelemetry {
    pub rounds_checked: u64,
    pub prefix_hits: u64,
    pub prefix_breaks: u64,
    pub static_prefix_violations: u64,
    pub compaction_resets: u64,
}

/// Detailed verification verdict returned by [`PromptCacheGuard::verify_prefix_with_tools`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptCacheCheck {
    pub cache_hit_eligible: bool,
    pub static_prefix_intact: bool,
    pub tools_prefix_intact: bool,
    pub transcript_prefix_intact: bool,
    pub matched_prefix_items: usize,
    pub total_items: usize,
    pub warning: Option<String>,
}

/// Tracks prefix stability across rounds so regressions that accidentally mutate
/// `system_prompt`, tool definitions, or earlier cached turns are detected
/// immediately.
#[derive(Clone, Debug, Default)]
pub struct PromptCacheGuard {
    system_prompt_sha256: String,
    tools_sha256: Option<String>,
    // The source may only append while its identity is unchanged. A replacement
    // or fork must compare the entire prefix against the saved hashes again.
    source: Option<Arc<()>>,
    last_prefix_sha256: OnceLock<String>,
    last_item_hashes: Vec<String>,
    pending_compaction_reset: bool,
    telemetry: PromptCacheTelemetry,
}

impl PromptCacheGuard {
    #[must_use]
    pub fn new(system_prompt: &str) -> Self {
        Self {
            system_prompt_sha256: sha256_hex(system_prompt.as_bytes()),
            tools_sha256: None,
            source: None,
            last_prefix_sha256: OnceLock::new(),
            last_item_hashes: Vec::new(),
            pending_compaction_reset: false,
            telemetry: PromptCacheTelemetry::default(),
        }
    }

    #[must_use]
    pub fn with_tools(system_prompt: &str, tools: &[ToolDefinition]) -> Self {
        let mut guard = Self::new(system_prompt);
        guard.tools_sha256 = Some(hash_tool_definitions(tools));
        guard
    }

    #[must_use]
    pub fn system_prompt_hash(&self) -> &str {
        &self.system_prompt_sha256
    }

    #[must_use]
    pub fn tools_hash(&self) -> Option<&str> {
        self.tools_sha256.as_deref()
    }

    #[must_use]
    pub fn last_prefix_hash(&self) -> &str {
        if self.telemetry.rounds_checked == 0 {
            return "";
        }
        self.last_prefix_sha256.get_or_init(|| hash_item_prefix(&self.last_item_hashes))
    }

    #[must_use]
    pub fn telemetry(&self) -> PromptCacheTelemetry {
        self.telemetry
    }

    /// Marks an intentional compaction boundary so the next verification resets
    /// the transcript prefix baseline without treating compaction as an
    /// accidental mid-session prefix mutation. Static `system_prompt` and
    /// `tools` invariance remain strictly enforced.
    pub fn note_compaction(&mut self) {
        self.pending_compaction_reset = true;
        self.telemetry.compaction_resets = self.telemetry.compaction_resets.saturating_add(1);
    }

    /// Explicitly asserts that the frozen static prefix (`system_prompt` and
    /// optional `tools`) has not mutated.
    pub fn assert_static_prefix(
        &self,
        system_prompt: &str,
        tools: Option<&[ToolDefinition]>,
    ) -> Result<(), String> {
        let current_sys = sha256_hex(system_prompt.as_bytes());
        if !self.system_prompt_sha256.is_empty() && current_sys != self.system_prompt_sha256 {
            return Err("Prompt Cache 静态 system_prompt 前缀在会话中途发生变化".to_owned());
        }
        if let (Some(expected_tools), Some(actual_tools)) = (&self.tools_sha256, tools) {
            let current_tools = hash_tool_definitions(actual_tools);
            if current_tools != *expected_tools {
                return Err("Prompt Cache 静态工具定义列表在会话中途发生变化".to_owned());
            }
        }
        Ok(())
    }

    /// Records the latest sent prefix and returns `true` when the previous
    /// static + transcript prefix remained byte-identical (KV cache hit eligible).
    pub fn verify_prefix(&mut self, system_prompt: &str, items: &[AgentItem]) -> bool {
        self.verify_prefix_detailed(system_prompt, None, items, None)
            .cache_hit_eligible
    }

    /// Verifies static `system_prompt`, static `tools`, and monotonic
    /// append-only transcript prefix invariance, updating telemetry counters.
    pub fn verify_prefix_with_tools(
        &mut self,
        system_prompt: &str,
        tools: &[ToolDefinition],
        items: &[AgentItem],
    ) -> PromptCacheCheck {
        self.verify_prefix_detailed(system_prompt, Some(&hash_tool_definitions(tools)), items, None)
    }

    pub(super) fn with_snapshot(system_prompt: &str, tools: &ToolSnapshot) -> Self {
        let mut guard = Self::new(system_prompt);
        guard.tools_sha256 = Some(tools.hash.clone());
        guard
    }

    pub(super) fn verify_transcript(
        &mut self,
        system_prompt: &str,
        tools: &ToolSnapshot,
        transcript: &SessionTranscript,
    ) -> PromptCacheCheck {
        self.verify_prefix_detailed(
            system_prompt,
            Some(&tools.hash),
            transcript.items(),
            Some(&transcript.source),
        )
    }

    fn verify_prefix_detailed(
        &mut self,
        system_prompt: &str,
        tools_hash: Option<&str>,
        items: &[AgentItem],
        source: Option<&Arc<()>>,
    ) -> PromptCacheCheck {
        self.telemetry.rounds_checked = self.telemetry.rounds_checked.saturating_add(1);

        let current_sys_hash = sha256_hex(system_prompt.as_bytes());
        let static_prefix_intact = if self.system_prompt_sha256.is_empty() {
            self.system_prompt_sha256 = current_sys_hash;
            true
        } else {
            current_sys_hash == self.system_prompt_sha256
        };

        let tools_prefix_intact = match (tools_hash, &self.tools_sha256) {
            (Some(actual), Some(expected)) => actual == expected,
            (Some(actual), None) => {
                self.tools_sha256 = Some(actual.to_owned());
                true
            }
            (None, _) => true,
        };

        let previous_len = self.last_item_hashes.len();
        let reset = std::mem::take(&mut self.pending_compaction_reset) || previous_len == 0;
        let append_only = !reset && previous_len <= items.len()
            && self.source.as_ref().zip(source).is_some_and(|(a, b)| Arc::ptr_eq(a, b));
        let matched_prefix_items = if append_only {
            self.last_item_hashes.extend(items[previous_len..].iter().map(hash_agent_item));
            previous_len
        } else {
            let current: Vec<_> = items.iter().map(hash_agent_item).collect();
            let matched = if reset {
                current.len()
            } else {
                self.last_item_hashes.iter().zip(&current).take_while(|(a, b)| a == b).count()
            };
            self.last_item_hashes = current;
            matched
        };
        if !append_only || previous_len != items.len() {
            self.last_prefix_sha256.take();
        }
        self.source = source.cloned();
        let transcript_prefix_intact = reset || matched_prefix_items == previous_len;

        let mut warnings = Vec::new();
        if !static_prefix_intact {
            self.telemetry.static_prefix_violations =
                self.telemetry.static_prefix_violations.saturating_add(1);
            warnings.push(
                "检测到静态 system_prompt 前缀发生变化，已破坏 Prompt Cache 命中".to_owned(),
            );
        }
        if !tools_prefix_intact {
            self.telemetry.static_prefix_violations =
                self.telemetry.static_prefix_violations.saturating_add(1);
            warnings.push("检测到静态工具定义前缀发生变化，已破坏 Prompt Cache 命中".to_owned());
        }
        if !transcript_prefix_intact {
            if matched_prefix_items < items.len() {
                let idx = matched_prefix_items;
                warnings.push(format!(
                    "检测到历史转录前缀在第 {idx} 项发生非单调改动（上次 {} 项，本次 {} 项），已破坏 Prompt Cache 命中",
                    previous_len,
                    items.len()
                ));
            } else {
                warnings.push(format!(
                    "检测到历史转录未经压缩即缩短（上次 {} 项，本次 {} 项），已破坏 Prompt Cache 命中",
                    previous_len,
                    items.len()
                ));
            }
        }

        let cache_hit_eligible =
            static_prefix_intact && tools_prefix_intact && transcript_prefix_intact;
        if cache_hit_eligible {
            self.telemetry.prefix_hits = self.telemetry.prefix_hits.saturating_add(1);
        } else {
            self.telemetry.prefix_breaks = self.telemetry.prefix_breaks.saturating_add(1);
        }

        let warning = (!warnings.is_empty()).then(|| warnings.join("；"));
        PromptCacheCheck {
            cache_hit_eligible,
            static_prefix_intact,
            tools_prefix_intact,
            transcript_prefix_intact,
            matched_prefix_items,
            total_items: items.len(),
            warning,
        }
    }
}

// ============================================================================
// SessionTranscript
// ============================================================================

/// Append-only structured transcript for one [`super::session::AgentSession`].
///
/// Intentionally named `SessionTranscript` (with [`Self::append`]) so callers
/// never collide with CELLAN's M6 `history.push*` undo-stack lexical guard.
#[derive(Debug, Default)]
pub struct SessionTranscript {
    items: Arc<Vec<AgentItem>>,
    next_item_id: ItemId,
    tokens: usize,
    source: Arc<()>,
}

impl Clone for SessionTranscript {
    fn clone(&self) -> Self {
        Self {
            items: Arc::clone(&self.items),
            next_item_id: self.next_item_id,
            tokens: self.tokens,
            // Clones can grow different tails after the same prefix.
            source: Arc::new(()),
        }
    }
}

impl SessionTranscript {
    #[must_use]
    pub fn new() -> Self {
        Self {
            next_item_id: 1,
            ..Self::default()
        }
    }

    /// Reconstructs a transcript from previously persisted items while advancing
    /// `next_item_id` past every existing item ID.
    #[must_use]
    pub fn from_items(items: Vec<AgentItem>) -> Self {
        let mut transcript = Self::new();
        transcript.replace_items(items);
        transcript
    }

    pub fn allocate_item_id(&mut self) -> ItemId {
        if self.next_item_id == 0 {
            self.next_item_id = 1;
        }
        let id = self.next_item_id;
        self.next_item_id = self.next_item_id.saturating_add(1);
        id
    }

    pub fn append(&mut self, item: AgentItem) {
        let floor = item.item_id().saturating_add(1);
        if self.next_item_id < floor {
            self.next_item_id = floor;
        }
        self.tokens = self.tokens.saturating_add(ContextManager::estimate_item_tokens(&item));
        Arc::make_mut(&mut self.items).push(item);
    }

    pub(super) fn shared_items(&self) -> Arc<Vec<AgentItem>> {
        Arc::clone(&self.items)
    }

    pub(super) fn estimated_tokens(&self, system_prompt: &str, tool_tokens: usize) -> usize {
        ContextManager::estimate_text_tokens(system_prompt)
            .saturating_add(tool_tokens)
            .saturating_add(self.tokens)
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
        let tokens = ContextManager::estimate_items(&items);
        self.replace_with_budget(items, tokens);
    }

    fn replace_with_budget(&mut self, items: Vec<AgentItem>, tokens: usize) {
        let max_id = items.iter().map(AgentItem::item_id).max().unwrap_or(0);
        let floor = max_id.saturating_add(1).max(1);
        if self.next_item_id < floor {
            self.next_item_id = floor;
        }
        self.tokens = tokens;
        self.items = Arc::new(items);
        self.source = Arc::new(());
    }

    /// Returns the most recent primary (non-steered) user goal, falling back to
    /// the latest user message if all messages were steered.
    #[must_use]
    pub fn active_user_goal(&self) -> Option<&str> {
        self.items
            .iter()
            .rev()
            .find_map(|item| match item {
                AgentItem::UserMessage {
                    text,
                    steered: false,
                    ..
                } if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
            .or_else(|| {
                self.items.iter().rev().find_map(|item| match item {
                    AgentItem::UserMessage { text, .. } if !text.trim().is_empty() => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
            })
    }

    /// Collects all exported files recorded across tool outputs in order.
    #[must_use]
    pub fn collected_exported_files(&self) -> Vec<ExportedFileRecord> {
        let mut exported = Vec::new();
        for item in self.items.iter() {
            if let AgentItem::ToolOutput { exported_files, .. } = item {
                exported.extend(exported_files.iter().cloned());
            }
        }
        exported
    }

    /// Validates that every `ToolCall` and `ToolOutput` in the transcript has a
    /// matching partner by `call_id` (and no orphan outputs exist).
    pub fn validate_tool_pairing(&self) -> Result<(), String> {
        validate_items_tool_pairing(&self.items)
    }
}

/// Validates strict 1:1 `ToolCall` <-> `ToolOutput` pairing across an item slice.
pub fn validate_items_tool_pairing(items: &[AgentItem]) -> Result<(), String> {
    let mut call_ids = HashSet::new();
    let mut output_ids = HashSet::new();
    for item in items {
        match item {
            AgentItem::ToolCall { call_id, .. } => {
                call_ids.insert(call_id.as_str());
            }
            AgentItem::ToolOutput { call_id, .. } => {
                if !call_ids.contains(call_id.as_str()) {
                    return Err(format!("存在缺少前置 ToolCall 的孤立 ToolOutput: {call_id}"));
                }
                output_ids.insert(call_id.as_str());
            }
            _ => {}
        }
    }
    for call_id in call_ids {
        if !output_ids.contains(call_id) {
            return Err(format!("存在缺少 ToolOutput 配对的 ToolCall: {call_id}"));
        }
    }
    Ok(())
}

// ============================================================================
// TurnLoopGuard (Unbounded-Round Circuit Breaker)
// ============================================================================

/// Default thresholds for [`TurnLoopGuard`]. No fixed round cap exists.
const DEFAULT_MAX_CONSECUTIVE_PARSE_ERRORS: usize = 4;
const DEFAULT_TOOL_ERROR_NUDGE_STREAK: usize = 3;
const DEFAULT_MAX_CONSECUTIVE_TOOL_ERRORS: usize = 6;
const DEFAULT_EXACT_LOOP_NUDGE_REPEATS: usize = 4;
const DEFAULT_EXACT_LOOP_STOP_AFTER_NUDGE: usize = 2;
const DEFAULT_PING_PONG_WINDOW: usize = 6;
const DEFAULT_RECENT_ROUNDS_CAP: usize = 12;

/// Verdict emitted by [`TurnLoopGuard`] after observing one tool round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LoopCheckVerdict {
    Continue,
    Nudge(String),
    Break(String),
}

/// Configurable thresholds for [`TurnLoopGuard`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopGuardConfig {
    pub max_consecutive_parse_errors: usize,
    pub tool_error_nudge_streak: usize,
    pub max_consecutive_tool_errors: usize,
    pub exact_loop_nudge_repeats: usize,
    pub exact_loop_stop_after_nudge: usize,
    pub ping_pong_window: usize,
    pub recent_rounds_cap: usize,
}

impl Default for LoopGuardConfig {
    fn default() -> Self {
        Self {
            max_consecutive_parse_errors: DEFAULT_MAX_CONSECUTIVE_PARSE_ERRORS,
            tool_error_nudge_streak: DEFAULT_TOOL_ERROR_NUDGE_STREAK,
            max_consecutive_tool_errors: DEFAULT_MAX_CONSECUTIVE_TOOL_ERRORS,
            exact_loop_nudge_repeats: DEFAULT_EXACT_LOOP_NUDGE_REPEATS,
            exact_loop_stop_after_nudge: DEFAULT_EXACT_LOOP_STOP_AFTER_NUDGE,
            ping_pong_window: DEFAULT_PING_PONG_WINDOW,
            recent_rounds_cap: DEFAULT_RECENT_ROUNDS_CAP,
        }
    }
}

/// Unbounded-round loop, parse-error, and ping-pong circuit breaker.
#[derive(Clone, Debug)]
pub struct TurnLoopGuard {
    config: LoopGuardConfig,
    consecutive_parse_errors: usize,
    consecutive_tool_errors: usize,
    recent_signatures: VecDeque<(u64, u64, bool)>,
    loop_nudged: bool,
    rounds_since_nudge: usize,
}

impl Default for TurnLoopGuard {
    fn default() -> Self {
        Self::with_config(LoopGuardConfig::default())
    }
}

impl TurnLoopGuard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_config(config: LoopGuardConfig) -> Self {
        Self {
            config,
            consecutive_parse_errors: 0,
            consecutive_tool_errors: 0,
            recent_signatures: VecDeque::new(),
            loop_nudged: false,
            rounds_since_nudge: 0,
        }
    }

    pub fn reset_parse_errors(&mut self) {
        self.consecutive_parse_errors = 0;
    }

    pub fn record_parse_error(&mut self) -> Result<(), String> {
        self.consecutive_parse_errors = self.consecutive_parse_errors.saturating_add(1);
        if self.consecutive_parse_errors >= self.config.max_consecutive_parse_errors {
            Err(format!(
                "连续 {} 轮工具调用格式解析失败，已自动中止以防死循环。",
                self.config.max_consecutive_parse_errors
            ))
        } else {
            Ok(())
        }
    }

    #[must_use]
    pub fn consecutive_parse_errors(&self) -> usize {
        self.consecutive_parse_errors
    }

    #[must_use]
    pub fn consecutive_tool_errors(&self) -> usize {
        self.consecutive_tool_errors
    }

    fn is_repeating_tail(&self, repeats: usize) -> bool {
        let n = self.recent_signatures.len();
        if repeats == 0 || n < repeats {
            return false;
        }
        let last = self.recent_signatures[n - 1];
        self.recent_signatures
            .iter()
            .skip(n - repeats)
            .all(|entry| entry.0 == last.0 && entry.1 == last.1)
    }

    fn is_ping_pong_tail(&self) -> bool {
        let window = self.config.ping_pong_window;
        let n = self.recent_signatures.len();
        if window < 4 || n < window {
            return false;
        }
        let start = n - window;
        let a = self.recent_signatures[start];
        let b = self.recent_signatures[start + 1];
        if a.0 == b.0 && a.1 == b.1 {
            return false;
        }
        for offset in 0..window {
            let entry = self.recent_signatures[start + offset];
            if entry.2 {
                return false;
            }
            let expected = if offset % 2 == 0 { a } else { b };
            if entry.0 != expected.0 || entry.1 != expected.1 {
                return false;
            }
        }
        true
    }

    pub fn observe_round(
        &mut self,
        calls: &[ProviderToolCall],
        all_failed: bool,
        mutated_workbook: bool,
        obs_signature: u64,
    ) -> LoopCheckVerdict {
        self.consecutive_parse_errors = 0;

        if all_failed {
            self.consecutive_tool_errors = self.consecutive_tool_errors.saturating_add(1);
        } else {
            self.consecutive_tool_errors = 0;
        }

        if self.consecutive_tool_errors >= self.config.max_consecutive_tool_errors {
            return LoopCheckVerdict::Break(format!(
                "连续 {} 轮工具执行均报错且未恢复，已自动中止以防死循环。",
                self.config.max_consecutive_tool_errors
            ));
        }

        let batch_sig = hash_tool_batch(calls);
        let fp = (batch_sig, obs_signature, mutated_workbook);
        let prev = self.recent_signatures.back().copied();
        self.recent_signatures.push_back(fp);
        let cap = self.config.recent_rounds_cap.max(self.config.ping_pong_window);
        while self.recent_signatures.len() > cap {
            self.recent_signatures.pop_front();
        }

        if self.loop_nudged {
            self.rounds_since_nudge = self.rounds_since_nudge.saturating_add(1);
            let same_as_prev = prev.is_some_and(|p| p.0 == fp.0 && p.1 == fp.1);
            if mutated_workbook && !same_as_prev {
                self.loop_nudged = false;
                self.rounds_since_nudge = 0;
                return LoopCheckVerdict::Continue;
            }
            let still_repeating =
                self.is_repeating_tail(self.config.exact_loop_stop_after_nudge)
                    || self.is_ping_pong_tail();
            if self.rounds_since_nudge >= self.config.exact_loop_stop_after_nudge
                && still_repeating
            {
                return LoopCheckVerdict::Break(
                    "检测到 AI 在纠偏后仍连续重复相同无进展操作，已自动中止以防死循环。".to_owned(),
                );
            }
            if self.rounds_since_nudge >= 2 && !same_as_prev && !still_repeating && !all_failed {
                self.loop_nudged = false;
                self.rounds_since_nudge = 0;
            }
            return LoopCheckVerdict::Continue;
        }

        if self.is_repeating_tail(self.config.exact_loop_nudge_repeats) || self.is_ping_pong_tail()
        {
            self.loop_nudged = true;
            self.rounds_since_nudge = 0;
            return LoopCheckVerdict::Nudge(
                "[程序提示] 检测到最近多轮在重复相同或交替工具调用且结果无变化。请勿继续重复查询，请直接基于已有信息执行下一步操作或向用户汇总结果。".to_owned(),
            );
        }

        if self.consecutive_tool_errors == self.config.tool_error_nudge_streak {
            return LoopCheckVerdict::Nudge(
                "[程序提示] 已连续多轮工具执行报错，请先核对工作表名、单元格坐标或参数格式后再试；若确实受阻，请直接向用户说明原因。".to_owned(),
            );
        }

        LoopCheckVerdict::Continue
    }
}

// ============================================================================
// ContextManager (Token Budgeting, Environment Deltas & 3-Tier Compaction)
// ============================================================================

/// Options passed to [`ContextManager::maybe_compact`].
#[derive(Clone, Debug)]
pub struct CompactionOptions<'a> {
    pub config: &'a ModelProviderConfig,
    pub system_prompt: &'a str,
    pub tool_tokens: usize,
    pub previous_response_id: Option<&'a str>,
    pub custom_instructions: Option<&'a str>,
    pub force: bool,
    pub keep_recent_override: Option<usize>,
    /// When `true` (e.g. reactive HTTP 400 context overflow on ChatCompletions
    /// without a `/responses/compact` endpoint), skip remote/LLM compaction
    /// calls and fold locally with [`CompactionMode::DeterministicFallback`]
    /// so we do not send another overflowing completion request.
    pub deterministic_only: bool,
}

/// Summary returned when [`ContextManager::maybe_compact`] compacts a transcript.
#[derive(Clone, Debug, PartialEq)]
pub struct CompactionOutcome {
    pub mode: CompactionMode,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub compacted_items: usize,
    pub summary_item: AgentItem,
    pub usage: TokenUsage,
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
            max_context_tokens: max_context_tokens.max(1_024),
            ..Self::default()
        }
    }

    /// Conservative token estimate for a string accounting for ASCII (~4 bytes/token)
    /// and CJK/non-ASCII density (~1 token/char).
    #[must_use]
    pub fn estimate_text_tokens(text: &str) -> usize {
        let mut ascii_bytes = 0usize;
        let mut non_ascii_chars = 0usize;
        for ch in text.chars() {
            if ch.is_ascii() {
                ascii_bytes += 1;
            } else {
                non_ascii_chars += 1;
            }
        }
        ascii_bytes.div_ceil(4).saturating_add(non_ascii_chars)
    }

    /// Conservative token estimate for one multimodal image attachment, accounting
    /// for vision tile cost plus encoded Base64 payload weight so multi-turn image
    /// sessions trigger compaction before exceeding provider context or body limits.
    #[must_use]
    pub fn estimate_image_tokens(img: &ImageAttachment) -> usize {
        const BASE_IMAGE_TOKENS: usize = 1_024;
        let payload_weight = img.base64_data.trim().len().div_ceil(512);
        let meta = Self::estimate_text_tokens(&img.label)
            .saturating_add(Self::estimate_text_tokens(&img.mime_type));
        BASE_IMAGE_TOKENS
            .saturating_add(payload_weight)
            .saturating_add(meta)
    }

    /// Estimates token weight of a single [`AgentItem`] including structural overhead.
    #[must_use]
    pub fn estimate_item_tokens(item: &AgentItem) -> usize {
        #[cfg(test)]
        ITEM_VISITS.with(|v| v.set((v.get().0 + 1, v.get().1)));
        const ITEM_OVERHEAD: usize = 10;
        let body = match item {
            AgentItem::UserMessage {
                text,
                attachments,
                images,
                ..
            } => {
                let mut t = Self::estimate_text_tokens(text);
                for a in attachments {
                    t = t.saturating_add(Self::estimate_text_tokens(a));
                }
                for img in images {
                    t = t.saturating_add(Self::estimate_image_tokens(img));
                }
                t
            }
            AgentItem::EnvironmentContext { content, .. } => Self::estimate_text_tokens(content),
            AgentItem::Reasoning {
                summary,
                raw_content,
                encrypted_content,
                ..
            } => {
                let mut t = Self::estimate_text_tokens(summary);
                if let Some(raw) = raw_content {
                    t = t.saturating_add(Self::estimate_text_tokens(raw));
                }
                if let Some(enc) = encrypted_content {
                    t = t.saturating_add(enc.len().div_ceil(4));
                }
                t
            }
            AgentItem::AssistantMessage { text, .. } => Self::estimate_text_tokens(text),
            AgentItem::ToolCall {
                call_id,
                name,
                arguments,
                ..
            } => {
                let args_str = serde_json::to_string(arguments).unwrap_or_default();
                Self::estimate_text_tokens(call_id)
                    .saturating_add(Self::estimate_text_tokens(name))
                    .saturating_add(Self::estimate_text_tokens(&args_str))
            }
            AgentItem::ToolOutput {
                call_id,
                tool_name,
                output,
                summary,
                exported_files,
                ..
            } => {
                let out_str = serde_json::to_string(output).unwrap_or_default();
                let mut t = Self::estimate_text_tokens(call_id)
                    .saturating_add(Self::estimate_text_tokens(tool_name))
                    .saturating_add(Self::estimate_text_tokens(summary))
                    .saturating_add(Self::estimate_text_tokens(&out_str));
                for file in exported_files {
                    t = t
                        .saturating_add(Self::estimate_text_tokens(&file.display_name))
                        .saturating_add(Self::estimate_text_tokens(&file.virtual_path));
                }
                t
            }
            AgentItem::CompactionSummary { summary_text, response_window, .. } => {
                let summary = Self::estimate_text_tokens(summary_text);
                response_window.as_ref().and_then(|window| serde_json::to_string(window).ok())
                    .map_or(summary, |text| summary.max(Self::estimate_text_tokens(&text)))
            }
        };
        body.saturating_add(ITEM_OVERHEAD)
    }

    /// Conservative token estimate accounting for ASCII and CJK UTF-8 density.
    #[must_use]
    pub fn estimate_tokens(&self, system_prompt: &str, items: &[AgentItem]) -> usize {
        self.estimate_tokens_with_tools(system_prompt, &[], items)
    }

    /// Conservative token estimate including static `tools` JSON schemas.
    #[must_use]
    pub fn estimate_tokens_with_tools(
        &self,
        system_prompt: &str,
        tools: &[ToolDefinition],
        items: &[AgentItem],
    ) -> usize {
        Self::estimate_text_tokens(system_prompt)
            .saturating_add(Self::estimate_tool_tokens(tools))
            .saturating_add(Self::estimate_items(items))
    }

    fn estimate_tool_tokens(tools: &[ToolDefinition]) -> usize {
        let mut total = 0usize;
        for def in tools {
            total = total
                .saturating_add(Self::estimate_text_tokens(&def.name))
                .saturating_add(Self::estimate_text_tokens(&def.description))
                .saturating_add(
                    serde_json::to_string(&def.parameters)
                        .map_or(0, |s| Self::estimate_text_tokens(&s)),
                )
                .saturating_add(8);
        }
        total
    }

    fn estimate_items(items: &[AgentItem]) -> usize {
        items.iter().map(Self::estimate_item_tokens).fold(0, usize::saturating_add)
    }

    #[must_use]
    pub fn compaction_threshold(&self) -> usize {
        self.max_context_tokens
            .saturating_mul(self.compact_trigger_ratio_pct)
            / 100
    }

    #[must_use]
    pub fn needs_compaction(&self, system_prompt: &str, items: &[AgentItem]) -> bool {
        self.estimate_tokens(system_prompt, items) >= self.compaction_threshold()
    }

    #[must_use]
    pub fn needs_compaction_with_tools(
        &self,
        system_prompt: &str,
        tools: &[ToolDefinition],
        items: &[AgentItem],
    ) -> bool {
        self.estimate_tokens_with_tools(system_prompt, tools, items) >= self.compaction_threshold()
    }

    /// Formats a trailing [`AgentItem::EnvironmentContext`] snapshot without
    /// mutating the immutable system prompt prefix.
    #[must_use]
    pub fn build_environment_item(
        &self,
        item_id: ItemId,
        turn_id: TurnId,
        env: &WorkbookEnvSnapshot,
        extra_notes: &[String],
    ) -> AgentItem {
        let mut lines = Vec::new();
        let wb_label = env.workbook_name.as_deref().unwrap_or("未命名工作簿");
        lines.push(format!(
            "[工作簿环境快照] 工作簿: {wb_label} | 活动工作表: {} | 选区: {} | 工作表数: {} | 版本: ({}, {}, {})",
            env.active_sheet_name,
            env.selection_a1,
            env.sheet_metas.len(),
            env.revision.doc_uid,
            env.revision.revision_gen,
            env.revision.wb_epoch
        ));

        let mut flags = Vec::new();
        if env.date_1904 {
            flags.push("1904日期系统");
        }
        if env.calc_pending {
            flags.push("存在待重算公式");
        }
        if env.in_collab_room {
            flags.push(if env.collab_room_lost {
                "协作房间断线"
            } else {
                "协作房间在线"
            });
        }
        if env.has_private_parts {
            flags.push("含受保护私有扩展部件");
        }
        if !flags.is_empty() {
            lines.push(format!("状态标记: {}", flags.join(" / ")));
        }

        if !env.sheet_metas.is_empty() {
            let mut sheet_parts = Vec::with_capacity(env.sheet_metas.len().min(24));
            for meta in env.sheet_metas.iter().take(24) {
                let mut desc = meta.name.clone();
                let mut tags = Vec::new();
                if meta.hidden {
                    tags.push("隐藏");
                }
                if meta.protected {
                    tags.push("保护");
                }
                if let Some((r1, c1, r2, c2)) = meta.used_bounds {
                    tags.push("有数据");
                    desc.push_str(&format!(
                        "[R{}C{}:R{}C{}]",
                        r1.saturating_add(1),
                        c1.saturating_add(1),
                        r2.saturating_add(1),
                        c2.saturating_add(1)
                    ));
                }
                if !tags.is_empty() {
                    desc.push_str(&format!("({})", tags.join(",")));
                }
                sheet_parts.push(desc);
            }
            if env.sheet_metas.len() > 24 {
                sheet_parts.push(format!("…共{}张表", env.sheet_metas.len()));
            }
            lines.push(format!("工作表列表: {}", sheet_parts.join(", ")));
        }

        for note in extra_notes {
            let trimmed = note.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_owned());
            }
        }

        AgentItem::EnvironmentContext {
            id: item_id,
            turn_id,
            content: lines.join("\n"),
            revision: Some(env.revision),
        }
    }

    /// Builds a compact environment delta item ONLY when semantic workbook
    /// environment state changed relative to `previous` (`doc_uid`, active sheet,
    /// selection, sheet names/identities/hidden/protected flags, collaboration
    /// status, `has_private_parts`) or when `extra_notes` are non-empty.
    ///
    /// Pure cell-edit revision ticks (`revision_gen`, `wb_epoch`, `cell_rev`,
    /// `coord_rev`, `used_bounds`) do NOT emit trailing `EnvironmentContext`
    /// items so prompt-cache prefixes stay clean and Chat Completions tool
    /// rounds end cleanly on the `tool` observation.
    #[must_use]
    pub fn build_environment_delta_item(
        &self,
        item_id: ItemId,
        turn_id: TurnId,
        previous: Option<&WorkbookEnvSnapshot>,
        current: &WorkbookEnvSnapshot,
        extra_notes: &[String],
    ) -> Option<AgentItem> {
        let Some(prev) = previous else {
            return Some(self.build_environment_item(item_id, turn_id, current, extra_notes));
        };
        let mut delta_lines = Vec::new();
        if prev.revision.doc_uid != current.revision.doc_uid {
            delta_lines.push(format!(
                "工作簿切换: doc_uid {} -> {}",
                prev.revision.doc_uid, current.revision.doc_uid
            ));
        }
        if prev.active_sheet_name != current.active_sheet_name
            || prev.active_sheet_identity != current.active_sheet_identity
        {
            delta_lines.push(format!(
                "活动工作表切换: {} -> {}",
                prev.active_sheet_name, current.active_sheet_name
            ));
        }
        if prev.selection_a1 != current.selection_a1 || prev.selection_rect != current.selection_rect
        {
            delta_lines.push(format!(
                "选区变更: {} -> {}",
                prev.selection_a1, current.selection_a1
            ));
        }
        let prev_sheets_semantic: Vec<(u64, &str, bool, bool)> = prev
            .sheet_metas
            .iter()
            .map(|m| (m.identity, m.name.as_str(), m.hidden, m.protected))
            .collect();
        let curr_sheets_semantic: Vec<(u64, &str, bool, bool)> = current
            .sheet_metas
            .iter()
            .map(|m| (m.identity, m.name.as_str(), m.hidden, m.protected))
            .collect();
        if prev_sheets_semantic != curr_sheets_semantic {
            let old: std::collections::HashMap<_, _> = prev.sheet_metas.iter()
                .map(|m| (m.identity, m)).collect();
            let mut names = Vec::new();
            for m in &current.sheet_metas {
                if old.get(&m.identity).is_none_or(|p| {
                    (p.hidden, p.protected, &p.name) != (m.hidden, m.protected, &m.name)
                }) {
                    names.push(format!("{}({},{})", m.name,
                        if m.hidden { "隐藏" } else { "可见" },
                        if m.protected { "受保护" } else { "未保护" }));
                    if names.len() == 24 { break; }
                }
            }
            if names.is_empty() {
                names.extend(current.sheet_metas.iter().take(24).map(|m| m.name.clone()));
            }
            delta_lines.push(format!(
                "工作表结构变更({}张): {}",
                current.sheet_metas.len(),
                names.join(", ")
            ));
        }
        if prev.in_collab_room != current.in_collab_room
            || prev.collab_room_lost != current.collab_room_lost
        {
            delta_lines.push(format!(
                "协作状态变更: in_room={} lost={}",
                current.in_collab_room, current.collab_room_lost
            ));
        }
        if prev.has_private_parts != current.has_private_parts {
            delta_lines.push(format!(
                "原生扩展部件状态变更: has_private_parts={}",
                current.has_private_parts
            ));
        }
        for note in extra_notes {
            let trimmed = note.trim();
            if !trimmed.is_empty() {
                delta_lines.push(trimmed.to_owned());
            }
        }
        if delta_lines.is_empty() {
            return None;
        }
        let content = format!("[工作簿环境增量]\n{}", delta_lines.join("\n"));
        Some(AgentItem::EnvironmentContext {
            id: item_id,
            turn_id,
            content,
            revision: Some(current.revision),
        })
    }

    /// Token-aware 3-tier compaction coordinator:
    /// 1. Provider-native compaction (`ModelProvider::compact`, e.g., `/responses/compact`);
    /// 2. Model-driven semantic summarization prompt via `ModelProvider::stream_round`;
    /// 3. Deterministic structural fold fallback preserving every `ToolCall` <-> `ToolOutput` pair.
    pub fn maybe_compact(
        &self,
        transcript: &mut SessionTranscript,
        provider: &dyn ModelProvider,
        opts: CompactionOptions<'_>,
        cancel: &CancelToken,
    ) -> Result<Option<CompactionOutcome>, String> {
        cancel.check()?;
        let tokens_before = transcript.estimated_tokens(opts.system_prompt, opts.tool_tokens);
        if !opts.force && tokens_before < self.compaction_threshold() {
            return Ok(None);
        }

        let keep_recent = opts.keep_recent_override.unwrap_or(self.keep_recent_items);
        let split_idx = choose_safe_compaction_split(transcript.items(), keep_recent, opts.force);
        if split_idx == 0 {
            return Ok(None);
        }

        let previous = transcript.shared_items();
        let (older, recent) = previous.split_at(split_idx);
        let compacted_count = older.len();

        let semantic_instructions = build_semantic_compaction_instructions(opts.custom_instructions);

        let mut selected: Option<CompactionResponse> = None;
        if !opts.deterministic_only {
            // Strip heavy Base64 payloads before sending older turns to `/responses/compact`.
            let mut older_for_compact = older.to_vec();
            strip_all_turn_images(&mut older_for_compact);
            // Tier 1: Provider-native compaction (remote `/responses/compact` or provider-handled).
            let compact_req = CompactionRequest {
                config: opts.config.clone(),
                system_prompt: opts.system_prompt.to_owned(),
                items: older_for_compact,
                previous_response_id: opts.previous_response_id.map(str::to_owned),
                custom_instructions: Some(semantic_instructions.clone()),
            };

            if let Ok(resp) = provider.compact(compact_req, cancel.clone()) {
                let has_replacement = resp
                    .replacement_items
                    .as_ref()
                    .is_some_and(|r| !r.is_empty());
                if has_replacement || !resp.summary_text.trim().is_empty() {
                    selected = Some(resp);
                }
            }
            cancel.check()?;

            // Tier 2: Model-driven semantic summarization prompt via `stream_round`.
            if selected.is_none() {
                if let Ok(Some(resp)) = run_local_llm_compaction(
                    provider,
                    opts.config,
                    older,
                    &semantic_instructions,
                    cancel,
                ) {
                    selected = Some(resp);
                }
                cancel.check()?;
            }
        }

        // Tier 3: Deterministic structured fold fallback.
        let response = selected.unwrap_or_else(|| CompactionResponse {
            mode: CompactionMode::DeterministicFallback,
            summary_text: build_deterministic_summary(older),
            replacement_items: None,
            usage: TokenUsage::default(),
        });

        let mut new_items = Vec::new();
        let mut mode = response.mode;

        if let Some(mut repl) = response.replacement_items.filter(|r| !r.is_empty()) {
            // Ensure replacement items preserve valid ToolCall <-> ToolOutput pairing;
            // if server returned an unpaired slice, fall back to summary text only.
            if validate_items_tool_pairing(&repl).is_ok() {
                let has_summary_item = repl
                    .iter()
                    .any(|it| matches!(it, AgentItem::CompactionSummary { .. }));
                if !has_summary_item {
                    let preview = if response.summary_text.trim().is_empty() {
                        build_deterministic_summary(older)
                    } else {
                        response.summary_text.clone()
                    };
                    new_items.push(AgentItem::CompactionSummary {
                        id: transcript.allocate_item_id(),
                        response_window: None,
                        summary_text: preview,
                        compacted_items: compacted_count,
                        estimated_tokens_before: tokens_before,
                        estimated_tokens_after: 0,
                        mode,
                    });
                }
                // IDs returned by a provider are local to that response. Reusing
                // them can alias a retained timeline item or another compaction.
                for item in &mut repl {
                    let id = match item {
                        AgentItem::UserMessage { id, .. }
                        | AgentItem::EnvironmentContext { id, .. }
                        | AgentItem::Reasoning { id, .. }
                        | AgentItem::AssistantMessage { id, .. }
                        | AgentItem::ToolCall { id, .. }
                        | AgentItem::ToolOutput { id, .. } => id,
                        AgentItem::CompactionSummary {
                            id, compacted_items, estimated_tokens_before, ..
                        } => {
                            *compacted_items = compacted_count;
                            *estimated_tokens_before = tokens_before;
                            id
                        }
                    };
                    *id = transcript.allocate_item_id();
                }
                new_items.append(&mut repl);
            } else {
                let fallback_text = if response.summary_text.trim().is_empty() {
                    mode = CompactionMode::DeterministicFallback;
                    build_deterministic_summary(older)
                } else {
                    response.summary_text.clone()
                };
                new_items.push(AgentItem::CompactionSummary {
                    id: transcript.allocate_item_id(),
                    response_window: None,
                    summary_text: fallback_text,
                    compacted_items: compacted_count,
                    estimated_tokens_before: tokens_before,
                    estimated_tokens_after: 0,
                    mode,
                });
            }
        } else {
            let summary_text = if response.summary_text.trim().is_empty() {
                mode = CompactionMode::DeterministicFallback;
                build_deterministic_summary(older)
            } else {
                response.summary_text.clone()
            };
            new_items.push(AgentItem::CompactionSummary {
                id: transcript.allocate_item_id(),
                response_window: None,
                summary_text,
                compacted_items: compacted_count,
                estimated_tokens_before: tokens_before,
                estimated_tokens_after: 0,
                mode,
            });
        }

        new_items.extend_from_slice(recent);
        // Strip historical turn Base64 payloads from any retained older UserMessages so
        // compacted transcripts never keep re-uploading prior turns' screenshots.
        strip_historical_turn_images(&mut new_items);
        // The stamped token counts are local metadata, excluded from estimates.
        let item_tokens = Self::estimate_items(&new_items);
        let tokens_after = Self::estimate_text_tokens(opts.system_prompt)
            .saturating_add(opts.tool_tokens)
            .saturating_add(item_tokens);

        // Stamp final `estimated_tokens_after` on the leading CompactionSummary item.
        let mut emitted_summary_item = None;
        for item in &mut new_items {
            if let AgentItem::CompactionSummary {
                estimated_tokens_after,
                ..
            } = item
            {
                *estimated_tokens_after = tokens_after;
                emitted_summary_item = Some(item.clone());
                break;
            }
        }

        let summary_item = emitted_summary_item.unwrap_or_else(|| AgentItem::CompactionSummary {
            id: transcript.allocate_item_id(),
            response_window: None,
            summary_text: response.summary_text.clone(),
            compacted_items: compacted_count,
            estimated_tokens_before: tokens_before,
            estimated_tokens_after: tokens_after,
            mode,
        });

        transcript.replace_with_budget(new_items, item_tokens);

        Ok(Some(CompactionOutcome {
            mode,
            tokens_before,
            tokens_after,
            compacted_items: compacted_count,
            summary_item,
            usage: response.usage,
        }))
    }

    /// Runs remote -> local LLM -> deterministic fallback compaction over `transcript`.
    pub fn compact_transcript(
        &self,
        transcript: &mut SessionTranscript,
        provider: &dyn ModelProvider,
        system_prompt: &str,
        _revision: Option<WorkbookRevision>,
        cancel: &CancelToken,
    ) -> Result<CompactionResponse, String> {
        let default_cfg = ModelProviderConfig::default();
        let outcome = self.maybe_compact(
            transcript,
            provider,
            CompactionOptions {
                config: &default_cfg,
                system_prompt,
                tool_tokens: 0,
                previous_response_id: None,
                custom_instructions: None,
                force: true,
                keep_recent_override: None,
                deterministic_only: false,
            },
            cancel,
        )?;
        match outcome {
            Some(done) => {
                let summary_text = match &done.summary_item {
                    AgentItem::CompactionSummary { summary_text, .. } => summary_text.clone(),
                    _ => String::new(),
                };
                Ok(CompactionResponse {
                    mode: done.mode,
                    summary_text,
                    replacement_items: None,
                    usage: done.usage,
                })
            }
            None => Ok(CompactionResponse {
                mode: CompactionMode::DeterministicFallback,
                summary_text: String::new(),
                replacement_items: None,
                usage: TokenUsage::default(),
            }),
        }
    }
}

// ============================================================================
// Compaction Helpers (Atomic Tool Pairing + Semantic & Deterministic Folding)
// ============================================================================

/// Partitions `items` into indivisible ranges so no `ToolCall` is ever split
/// away from its matching `ToolOutput`s (or preceding `Reasoning` / `AssistantMessage`).
fn partition_atomic_groups(items: &[AgentItem]) -> Vec<Range<usize>> {
    let mut groups = Vec::new();
    let mut i = 0usize;
    let n = items.len();
    while i < n {
        let start = i;
        let mut open_calls: HashSet<&str> = HashSet::new();

        // Optional Reasoning + AssistantMessage preamble that leads directly into a ToolCall.
        if matches!(items[i], AgentItem::Reasoning { .. }) {
            i += 1;
            if i < n && matches!(items[i], AgentItem::AssistantMessage { .. }) {
                i += 1;
            }
        } else if matches!(items[i], AgentItem::AssistantMessage { .. }) {
            i += 1;
        }

        if i < n && matches!(items[i], AgentItem::ToolCall { .. }) {
            while i < n {
                if let AgentItem::ToolCall { call_id, .. } = &items[i] {
                    open_calls.insert(call_id.as_str());
                    i += 1;
                } else {
                    break;
                }
            }
            // Consume matching ToolOutputs (and any interleaved items until every open call closes).
            while i < n && !open_calls.is_empty() {
                match &items[i] {
                    AgentItem::ToolOutput { call_id, .. } => {
                        open_calls.remove(call_id.as_str());
                        i += 1;
                    }
                    AgentItem::ToolCall { call_id, .. } => {
                        open_calls.insert(call_id.as_str());
                        i += 1;
                    }
                    _ => {
                        i += 1;
                    }
                }
            }
            groups.push(start..i);
            continue;
        }

        if i == start {
            i += 1;
        }
        groups.push(start..i);
    }
    groups
}

fn choose_safe_compaction_split(items: &[AgentItem], keep_recent_items: usize, force: bool) -> usize {
    if items.len() <= 1 {
        return 0;
    }
    let groups = partition_atomic_groups(items);
    if groups.len() <= 1 {
        return 0;
    }

    let mut kept_items = 0usize;
    let mut first_kept_group = groups.len();
    for (g_idx, range) in groups.iter().enumerate().rev() {
        let group_len = range.end - range.start;
        if kept_items > 0 && kept_items.saturating_add(group_len) > keep_recent_items {
            break;
        }
        kept_items = kept_items.saturating_add(group_len);
        first_kept_group = g_idx;
        if kept_items >= keep_recent_items {
            break;
        }
    }

    if first_kept_group == 0 {
        if (force || has_historical_turn_images(items)) && groups.len() >= 2 {
            // Forced compaction (e.g. context overflow) or historical-image pressure:
            // compact at least the oldest atomic group while keeping the latest group intact.
            first_kept_group = groups.len().saturating_sub(1);
        } else {
            return 0;
        }
    }

    if let Some(start) = live_images_start(items)
        && items[start..].iter().any(|it| matches!(it, AgentItem::UserMessage { images, .. } if !images.is_empty()))
    {
        while first_kept_group > 0 && groups[first_kept_group].start > start {
            first_kept_group -= 1;
        }
    }
    let mut split_idx = groups[first_kept_group].start;

    // Paranoid check: ensure `items[split_idx..]` has no orphan ToolOutput referencing
    // a ToolCall before `split_idx`. If found, move `split_idx` leftwards to that call's group.
    loop {
        let recent_calls: HashSet<&str> = items[split_idx..]
            .iter()
            .filter_map(|it| match it {
                AgentItem::ToolCall { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect();
        let has_orphan_output = items[split_idx..].iter().any(|it| match it {
            AgentItem::ToolOutput { call_id, .. } => !recent_calls.contains(call_id.as_str()),
            _ => false,
        });
        if !has_orphan_output || first_kept_group == 0 {
            break;
        }
        first_kept_group -= 1;
        split_idx = groups[first_kept_group].start;
    }

    split_idx
}

fn build_semantic_compaction_instructions(custom_instructions: Option<&str>) -> String {
    let mut prompt = String::from(
        "请将以下较早的电子表格协作对话历史压缩为简洁、高保真的中文工作摘要（用于继续当前任务）。\n\
         必须严格保留以下事实（不要编造，未发生则省略）：\n\
         1. 当前用户核心目标与中途纠偏指令（Steer）；\n\
         2. 已验证的工作表结构、列映射关系、口径与关键定位坐标；\n\
         3. 已提交的工作簿修改摘要、撤销编号（undo_ids）及已交付的导出文件路径（/output 虚拟路径与文件名）；\n\
         4. 尚未解决的差异项、报错原因、被用户拒绝的操作及拒绝理由（Deny reason）；\n\
         5. 下一步待执行计划。",
    );
    if let Some(extra) = custom_instructions {
        let trimmed = extra.trim();
        if !trimmed.is_empty() {
            prompt.push_str("\n额外压缩要求：\n");
            prompt.push_str(trimmed);
        }
    }
    prompt
}

fn run_local_llm_compaction(
    provider: &dyn ModelProvider,
    config: &ModelProviderConfig,
    older_items: &[AgentItem],
    semantic_instructions: &str,
    cancel: &CancelToken,
) -> Result<Option<CompactionResponse>, String> {
    let digest = render_items_for_summarization(older_items, 24_000);
    let user_prompt = format!("{semantic_instructions}\n\n--- 待压缩历史记录 ---\n{digest}");
    let req = ProviderRequest {
        config: config.clone(),
        wire_api: config.wire_api,
        system_prompt:
            "你是电子表格 AI 执行层的上下文压缩器。只输出结构化摘要文本，不调用任何工具。"
                .to_owned(),
        items: vec![AgentItem::UserMessage {
            id: 1,
            text: user_prompt,
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        }].into(),
        tools: Arc::default(),
        parallel_tool_calls: false,
        previous_response_id: None,
        prompt_cache_key: None,
    };

    let mut final_text = String::new();
    let mut streamed_text = String::new();
    let mut usage = TokenUsage::default();
    let mut failed = false;

    let res = provider.stream_round(req, cancel.clone(), &mut |ev| match ev {
        ProviderEvent::TextDelta(delta) => streamed_text.push_str(&delta),
        ProviderEvent::Completed {
            visible_text,
            usage: round_usage,
            ..
        } => {
            final_text = visible_text;
            usage = round_usage;
        }
        ProviderEvent::ContextOverflow(_) | ProviderEvent::Failed(_) => {
            failed = true;
        }
        ProviderEvent::ResponseStarted { .. }
        | ProviderEvent::ReasoningDelta(_)
        | ProviderEvent::ResponseMessages(_)
        | ProviderEvent::ToolCallDelta { .. } => {}
    });

    if res.is_err() || failed {
        return Ok(None);
    }
    let summary = if !final_text.trim().is_empty() {
        final_text.trim().to_owned()
    } else {
        streamed_text.trim().to_owned()
    };
    if summary.is_empty() {
        return Ok(None);
    }

    Ok(Some(CompactionResponse {
        mode: CompactionMode::LocalLlm,
        summary_text: summary,
        replacement_items: None,
        usage,
    }))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

/// Formats a compact text placeholder for omitted historical image attachments
/// (labels only — never raw Base64).
pub(crate) fn format_omitted_images_note(images: &[ImageAttachment]) -> String {
    let labels: Vec<&str> = images
        .iter()
        .map(|img| {
            let trimmed = img.label.trim();
            if trimmed.is_empty() { "image" } else { trimmed }
        })
        .take(4)
        .collect();
    if images.len() > 4 {
        format!(
            "[已省略 {} 张历史图片：{} 等]",
            images.len(),
            labels.join("、")
        )
    } else if images.len() == 1 {
        format!("[已省略历史图片：{}]", labels[0])
    } else {
        format!("[已省略 {} 张历史图片：{}]", images.len(), labels.join("、"))
    }
}

/// Returns the index of the latest primary (non-steered) `UserMessage`, falling
/// back to the latest `UserMessage` if all are steered.
pub(crate) fn last_primary_user_index(items: &[AgentItem]) -> Option<usize> {
    items
        .iter()
        .rposition(|item| matches!(item, AgentItem::UserMessage { steered: false, .. }))
        .or_else(|| {
            items
                .iter()
                .rposition(|item| matches!(item, AgentItem::UserMessage { .. }))
        })
}

/// First item whose images are still sent. This is the latest user turn, or, when that turn has
/// no image of its own, the most recent answered turn that has one: a follow-up question usually
/// refers to it. Once a turn that sent the image got no reply, it is not carried over any more,
/// so a request the provider refuses because of its image cannot block every later message.
pub(crate) fn live_images_start(items: &[AgentItem]) -> Option<usize> {
    let latest = last_primary_user_index(items)?;
    let has_image =
        |item: &AgentItem| matches!(item, AgentItem::UserMessage { images, .. } if !images.is_empty());
    if items[latest..].iter().any(has_image) {
        return Some(latest);
    }
    let Some(image_idx) = items[..latest].iter().rposition(has_image) else {
        return Some(latest);
    };
    let answered = |from: usize| {
        items[from..latest].iter().any(|item| matches!(item, AgentItem::AssistantMessage { .. }))
    };
    let previous = last_primary_user_index(&items[..latest])?;
    if !answered(image_idx) || !answered(previous) {
        return Some(latest);
    }
    last_primary_user_index(&items[..=image_idx])
}

/// Returns `true` when any `UserMessage` strictly before [`live_images_start`] still
/// carries raw multimodal `images` payloads.
pub(crate) fn has_historical_turn_images(items: &[AgentItem]) -> bool {
    let Some(last_idx) = live_images_start(items) else {
        return false;
    };
    items[..last_idx].iter().any(|item| {
        matches!(item, AgentItem::UserMessage { images, .. } if !images.is_empty())
    })
}

/// Strips raw Base64 `images` from every `UserMessage` strictly preceding
/// [`live_images_start`], preserving a compact text placeholder with image labels.
pub(crate) fn strip_historical_turn_images(items: &mut [AgentItem]) -> usize {
    let Some(last_idx) = live_images_start(items) else {
        return 0;
    };
    strip_all_turn_images(&mut items[..last_idx])
}

fn strip_all_turn_images(items: &mut [AgentItem]) -> usize {
    let mut stripped = 0usize;
    for item in items {
        if let AgentItem::UserMessage { text, images, .. } = item
            && !images.is_empty()
        {
            let note = format_omitted_images_note(images);
            stripped = stripped.saturating_add(images.len());
            images.clear();
            if !text.contains(&note) {
                if !text.trim().is_empty() {
                    text.push('\n');
                }
                text.push_str(&note);
            }
        }
    }
    stripped
}

fn render_items_for_summarization(items: &[AgentItem], max_chars: usize) -> String {
    // Keep the initial goal and recent corrections/receipts in chronological order.
    let mut out = String::new();
    let mut tail = std::collections::VecDeque::<String>::new();
    let mut tail_len = 0;
    let mut clipped = false;
    let gap = "…(中间明细已截断)\n";
    for item in items {
        let line = match item {
            AgentItem::UserMessage {
                text,
                images,
                steered,
                ..
            } => {
                let tag = if *steered { "用户中途纠偏" } else { "用户目标" };
                let img_note = if images.is_empty() {
                    String::new()
                } else {
                    format!(" {}", format_omitted_images_note(images))
                };
                format!("[{tag}] {}{img_note}\n", truncate_chars(text.trim(), 600))
            }
            AgentItem::EnvironmentContext { content, .. } => {
                format!("[环境] {}\n", truncate_chars(content.trim(), 400))
            }
            AgentItem::AssistantMessage { text, .. } => {
                format!("[助手] {}\n", truncate_chars(text.trim(), 500))
            }
            AgentItem::ToolCall {
                name, arguments, ..
            } => {
                let args = serde_json::to_string(arguments).unwrap_or_default();
                format!("[工具调用:{name}] {}\n", truncate_chars(&args, 300))
            }
            AgentItem::ToolOutput {
                tool_name,
                ok,
                summary,
                output,
                is_denied,
                undo_ids,
                exported_files,
                ..
            } => {
                let status = if *is_denied {
                    "已拒绝"
                } else if *ok {
                    "成功"
                } else {
                    "失败"
                };
                let payload = serde_json::to_string(output).unwrap_or_default();
                let mut extra = String::new();
                if !undo_ids.is_empty() {
                    extra.push_str(&format!(" undo_ids={undo_ids:?}"));
                }
                if !exported_files.is_empty() {
                    let files: Vec<&str> = exported_files
                        .iter()
                        .map(|f| f.virtual_path.as_str())
                        .collect();
                    extra.push_str(&format!(" exports={files:?}"));
                }
                format!(
                    "[工具结果:{tool_name}:{status}]{extra} {} | {}\n",
                    truncate_chars(summary.trim(), 240),
                    truncate_chars(&payload, 360)
                )
            }
            AgentItem::CompactionSummary { summary_text, .. } => {
                format!("[既有摘要] {}\n", truncate_chars(summary_text.trim(), 800))
            }
            AgentItem::Reasoning { .. } => continue,
        };
        if tail.is_empty() && !clipped && out.len() + line.len() <= max_chars / 3 {
            out.push_str(&line);
            continue;
        }
        tail_len += line.len();
        tail.push_back(line);
        while out.len() + tail_len + if clipped { gap.len() } else { 0 } > max_chars {
            let Some(removed) = tail.pop_front() else { break };
            tail_len -= removed.len();
            clipped = true;
        }
    }
    if clipped && gap.len() + out.len() <= max_chars {
        out.push_str(gap);
    }
    for line in tail {
        out.push_str(&line);
    }
    out
}

/// Builds a deterministic structured summary preserving user goal, steers,
/// column mappings/keys found in outputs, committed edits, exported files,
/// approval denials, and unresolved errors.
#[must_use]
pub fn build_deterministic_summary(older_items: &[AgentItem]) -> String {
    let mut prior_summaries = Vec::new();
    let mut user_goals = Vec::new();
    let mut steers = Vec::new();
    let mut latest_env: Option<String> = None;
    let mut verified_mappings = Vec::new();
    let mut committed_actions = Vec::new();
    let mut exported_files: Vec<String> = Vec::new();
    let mut unresolved_issues = Vec::new();
    let mut tool_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();

    for item in older_items {
        match item {
            AgentItem::CompactionSummary { summary_text, .. } => {
                let trimmed = summary_text.trim();
                if !trimmed.is_empty() {
                    prior_summaries.push(truncate_chars(trimmed, 600));
                }
            }
            AgentItem::UserMessage {
                text,
                images,
                steered,
                ..
            } => {
                let trimmed = text.trim();
                let img_note = if images.is_empty() {
                    String::new()
                } else {
                    format!(" {}", format_omitted_images_note(images))
                };
                if trimmed.is_empty() && img_note.is_empty() {
                    continue;
                }
                let entry = format!("{}{img_note}", truncate_chars(trimmed, 300));
                if *steered {
                    steers.push(truncate_chars(&entry, 240));
                } else {
                    user_goals.push(entry);
                }
            }
            AgentItem::EnvironmentContext { content, .. } => {
                let first_line = content.lines().next().unwrap_or(content).trim();
                if !first_line.is_empty() {
                    latest_env = Some(truncate_chars(first_line, 240));
                }
            }
            AgentItem::ToolOutput {
                tool_name,
                ok,
                output,
                summary,
                is_denied,
                undo_ids,
                exported_files: files,
                ..
            } => {
                let entry = tool_counts.entry(tool_name.clone()).or_insert((0, 0));
                if *ok {
                    entry.0 += 1;
                } else {
                    entry.1 += 1;
                }

                // Extract column mapping / reconciliation hints if present in structured JSON.
                if let Some(obj) = output.as_object() {
                    for key in ["column_mapping", "mappings", "columns", "headers", "matched_keys"] {
                        if let Some(val) = obj.get(key) {
                            let s = serde_json::to_string(val).unwrap_or_default();
                            if !s.is_empty() && verified_mappings.len() < 8 {
                                verified_mappings.push(format!(
                                    "{tool_name}.{key}={}",
                                    truncate_chars(&s, 200)
                                ));
                            }
                        }
                    }
                    for key in ["discrepancies", "unmatched", "differences", "missing"] {
                        if let Some(val) = obj.get(key)
                            && !val.is_null()
                            && val != &JsonValue::Array(Vec::new())
                            && val != &JsonValue::from(0)
                            && unresolved_issues.len() < 10
                        {
                            let s = serde_json::to_string(val).unwrap_or_default();
                            unresolved_issues.push(format!(
                                "差异({tool_name}.{key}): {}",
                                truncate_chars(&s, 200)
                            ));
                        }
                    }
                }

                if !undo_ids.is_empty() {
                    committed_actions.push(format!(
                        "{tool_name}: {} (undo_ids={undo_ids:?})",
                        truncate_chars(summary.trim(), 160)
                    ));
                }
                for f in files {
                    exported_files.push(format!(
                        "{} ({}, {} bytes)",
                        f.virtual_path, f.display_name, f.bytes_written
                    ));
                }
                if *is_denied {
                    let reason = output
                        .get("reason")
                        .and_then(JsonValue::as_str)
                        .unwrap_or(summary.as_str());
                    unresolved_issues.push(format!(
                        "用户拒绝 {tool_name}: {}",
                        truncate_chars(reason.trim(), 200)
                    ));
                } else if !*ok {
                    let err = output
                        .get("error")
                        .and_then(JsonValue::as_str)
                        .unwrap_or(summary.as_str());
                    unresolved_issues.push(format!(
                        "工具失败 {tool_name}: {}",
                        truncate_chars(err.trim(), 200)
                    ));
                }
            }
            AgentItem::AssistantMessage { .. }
            | AgentItem::ToolCall { .. }
            | AgentItem::Reasoning { .. } => {}
        }
    }

    let mut sections = Vec::new();
    sections.push(format!(
        "[确定性上下文折叠摘要 | 已折叠 {} 条历史记录]",
        older_items.len()
    ));

    if let Some(prev) = prior_summaries.last() {
        sections.push(format!("先前摘要:\n{prev}"));
    }
    if let Some(goal) = user_goals.last() {
        sections.push(format!("当前用户目标: {goal}"));
    }
    if !steers.is_empty() {
        sections.push(format!("中途纠偏指令: {}", steers.join(" ; ")));
    }
    if let Some(env) = latest_env {
        sections.push(format!("最近环境状态: {env}"));
    }
    if !verified_mappings.is_empty() {
        sections.push(format!("已确认列映射/结构:\n- {}", verified_mappings.join("\n- ")));
    }
    if !committed_actions.is_empty() {
        sections.push(format!("已提交写入:\n- {}", committed_actions.join("\n- ")));
    }
    if !exported_files.is_empty() {
        sections.push(format!("已交付导出文件:\n- {}", exported_files.join("\n- ")));
    }
    if !unresolved_issues.is_empty() {
        sections.push(format!("未解决差异/报错/拒绝:\n- {}", unresolved_issues.join("\n- ")));
    }
    if !tool_counts.is_empty() {
        let stats: Vec<String> = tool_counts
            .into_iter()
            .map(|(name, (ok, err))| format!("{name}(成功:{ok},失败:{err})"))
            .collect();
        sections.push(format!("历史工具调用统计: {}", stats.join(", ")));
    }

    sections.join("\n")
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_runtime::protocol::{ToolSource, WireApi};
    use crate::ai_runtime::traits::SheetMetaSnapshot;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct MockCompactionProvider {
        remote_response: Option<Result<CompactionResponse, String>>,
        stream_summary: Option<String>,
        compact_calls: AtomicUsize,
        stream_calls: AtomicUsize,
    }

    impl ModelProvider for MockCompactionProvider {
        fn stream_round(
            &self,
            _req: ProviderRequest,
            _cancel: CancelToken,
            on_event: &mut dyn FnMut(ProviderEvent),
        ) -> Result<(), String> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            if let Some(text) = &self.stream_summary {
                on_event(ProviderEvent::TextDelta(text.clone()));
                on_event(ProviderEvent::Completed {
                    response_id: Some("resp-compact".to_owned()),
                    visible_text: text.clone(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage {
                        input_tokens: 100,
                        cached_input_tokens: 0,
                        output_tokens: 40,
                        reasoning_tokens: 0,
                        total_tokens: 140,
                    },
                });
                Ok(())
            } else {
                Err("stream unavailable".to_owned())
            }
        }

        fn supports_remote_compaction(&self, config: &ModelProviderConfig) -> bool {
            matches!(config.wire_api, WireApi::Responses)
        }

        fn compact(
            &self,
            _req: CompactionRequest,
            _cancel: CancelToken,
        ) -> Result<CompactionResponse, String> {
            self.compact_calls.fetch_add(1, Ordering::SeqCst);
            match &self.remote_response {
                Some(Ok(resp)) => Ok(resp.clone()),
                Some(Err(err)) => Err(err.clone()),
                None => Err("remote compact unsupported".to_owned()),
            }
        }
    }

    fn sample_tools() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "apply_workbook_patch".to_owned(),
                description: "Apply patch".to_owned(),
                parameters: serde_json::json!({"type": "object", "properties": {"ops": {"type": "array"}}}),
                strict: false,
            },
            ToolDefinition {
                name: "inspect_sheet".to_owned(),
                description: "Inspect sheet".to_owned(),
                parameters: serde_json::json!({"type": "object", "properties": {"sheet": {"type": "string"}}}),
                strict: false,
            },
        ]
    }

    fn sample_transcript_with_pairs() -> SessionTranscript {
        let mut tr = SessionTranscript::new();
        let id = tr.allocate_item_id();
        tr.append(AgentItem::UserMessage {
            id,
            text: "请核对客户应收台账并导出差异清单".to_owned(),
            attachments: vec!["/mnt/ledger.xlsx".to_owned()],
            images: Vec::new(),
            steered: false,
        });
        for round in 1..=6_u64 {
            let call_id = format!("call_{round}");
            let cid = tr.allocate_item_id();
            tr.append(AgentItem::ToolCall {
                id: cid,
                call_id: call_id.clone(),
                name: "inspect_sheet".to_owned(),
                arguments: serde_json::json!({"sheet": format!("Sheet{round}"), "range": "A1:F50"}),
                source: ToolSource::Native,
            });
            let oid = tr.allocate_item_id();
            let exported = if round == 2 {
                vec![ExportedFileRecord {
                    host_path: PathBuf::from("C:/out/diff.xlsx"),
                    display_name: "diff.xlsx".to_owned(),
                    virtual_path: "/output/diff.xlsx".to_owned(),
                    bytes_written: 4096,
                }]
            } else {
                Vec::new()
            };
            let output = if round == 1 {
                serde_json::json!({
                    "ok": true,
                    "column_mapping": {"客户名称": "B", "金额": "E"},
                    "payload": "x".repeat(400)
                })
            } else if round == 3 {
                serde_json::json!({
                    "ok": false,
                    "discrepancies": ["INV-009 差额 12.50"],
                    "error": "sheet locked"
                })
            } else {
                serde_json::json!({"ok": true, "rows": 50, "payload": "y".repeat(300)})
            };
            tr.append(AgentItem::ToolOutput {
                id: oid,
                call_id,
                tool_name: "inspect_sheet".to_owned(),
                ok: round != 3,
                output,
                summary: format!("round {round} done"),
                is_denied: false,
                duration_ms: 0,
                undo_ids: if round == 2 { vec![101] } else { Vec::new() },
                exported_files: exported,
            });
        }
        tr
    }

    #[cfg(windows)]
    fn test_process_peak_working_set_bytes() -> Option<usize> {
        use windows_sys::Win32::System::{
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            Threading::GetCurrentProcess,
        };
        let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        let mut info = PROCESS_MEMORY_COUNTERS { cb: size, ..Default::default() };
        // SAFETY: the current-process pseudo-handle is valid for this call.
        // The writable counters buffer is sized from its exact Windows ABI type.
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut info, size) };
        (ok != 0).then_some(info.PeakWorkingSetSize)
    }

    #[test]
    fn incremental_context_reuses_immutable_prefix_and_invalidates_replacements() {
        use crate::ai_runtime::provider::build_responses_request_body;
        let _env = crate::test_env::TestEnv::new("ai_cache_incremental");
        let mgr = ContextManager::default();
        let tools = ToolSnapshot::new(sample_tools().into());
        let mut fast = PromptCacheGuard::with_snapshot("SYS", &tools);
        let mut full = PromptCacheGuard::with_tools("SYS", &tools.definitions);
        let mut tr = SessionTranscript::new();
        let mut incremental = (0, 0);
        let mut rescanned = (0, 0);
        let mut prep = std::time::Duration::ZERO;
        let mut wire = std::time::Duration::ZERO;
        let mut total_bytes = 0;
        for round in 1..=64 {
            let call = AgentItem::ToolCall {
                id: (round * 2 - 1) as u64,
                call_id: format!("read_{round}"),
                name: "inspect_sheet".to_owned(),
                arguments: serde_json::json!({"sheet": "Sheet1"}),
                source: ToolSource::Native,
            };
            let output = AgentItem::ToolOutput {
                id: (round * 2) as u64,
                call_id: format!("read_{round}"),
                tool_name: "inspect_sheet".to_owned(),
                ok: true,
                output: serde_json::json!({"rows": 128, "data": "table-123".repeat(128)}),
                summary: format!("read {round}"),
                is_denied: false,
                duration_ms: 0,
                undo_ids: Vec::new(),
                exported_files: Vec::new(),
            };
            ITEM_VISITS.set((0, 0));
            let start = std::time::Instant::now();
            tr.append(call);
            tr.append(output);
            let budget = tr.estimated_tokens("SYS", tools.tokens);
            let check = fast.verify_transcript("SYS", &tools, &tr);
            let req = ProviderRequest {
                config: ModelProviderConfig::default(),
                wire_api: WireApi::Responses,
                system_prompt: "SYS".to_owned(),
                items: tr.shared_items(),
                tools: Arc::clone(&tools.definitions),
                parallel_tool_calls: true,
                previous_response_id: None,
                prompt_cache_key: None,
            };
            prep += start.elapsed();
            let (tokens, hashes) = ITEM_VISITS.replace((0, 0));
            incremental.0 += tokens;
            incremental.1 += hashes;

            let start = std::time::Instant::now();
            let body = build_responses_request_body(&req).to_string();
            wire += start.elapsed();
            total_bytes += body.len();
            let copied = ProviderRequest {
                items: Arc::new(tr.items().to_vec()),
                tools: sample_tools().into(),
                ..req.clone()
            };
            assert!(Arc::ptr_eq(&req.items, &tr.shared_items()));
            assert!(Arc::ptr_eq(&req.tools, &tools.definitions));
            assert_eq!(body, build_responses_request_body(&copied).to_string());
            assert_eq!(budget, mgr.estimate_tokens_with_tools("SYS", &tools.definitions, tr.items()));
            assert_eq!(check, full.verify_prefix_with_tools("SYS", &tools.definitions, tr.items()));
            assert_eq!(fast.last_prefix_hash(), full.last_prefix_hash());
            let (tokens, hashes) = ITEM_VISITS.get();
            rescanned.0 += tokens;
            rescanned.1 += hashes;

            // Only deterministic work is gated. Timing and test-process peak
            // (including the reference path) are observations for isolated runs.
            if matches!(round, 1 | 16 | 64) {
                assert_eq!(incremental, (round * 2, round * 2));
                assert_eq!(rescanned, (round * (round + 1), round * (round + 1)));
                #[cfg(windows)]
                let peak = test_process_peak_working_set_bytes();
                #[cfg(not(windows))]
                let peak: Option<usize> = None;
                eprintln!(
                    "rounds={round} incremental={incremental:?} full={rescanned:?} prep={prep:?} wire={wire:?} total_bytes={total_bytes} process_peak_bytes={peak:?}"
                );
            }
        }

        // A retained request stays immutable. Two forks can append different
        // data at the same index, which must force an actual prefix comparison.
        let old = tr.shared_items();
        let mut fork = tr.clone();
        for (t, text) in [(&mut tr, "first"), (&mut fork, "other")] {
            let id = t.allocate_item_id();
            t.append(AgentItem::UserMessage {
                id, text: text.to_owned(), attachments: Vec::new(), images: Vec::new(), steered: false,
            });
        }
        assert_eq!(old.len(), 128);
        assert!(fast.verify_transcript("SYS", &tools, &tr).cache_hit_eligible);
        let fork_check = fast.verify_transcript("SYS", &tools, &fork);
        assert!(!fork_check.transcript_prefix_intact);
        assert_eq!(fork_check.matched_prefix_items, 128);
        let mut restored = SessionTranscript::from_items(tr.items().to_vec());
        assert!(!fast.verify_transcript("SYS", &tools, &restored).transcript_prefix_intact);
        restored.replace_items(old.to_vec());
        assert!(!fast.verify_transcript("SYS", &tools, &restored).transcript_prefix_intact);
        assert_eq!(restored.estimated_tokens("SYS", tools.tokens),
            mgr.estimate_tokens_with_tools("SYS", &tools.definitions, &old));
        assert!(!fast.verify_transcript("changed", &tools, &restored).static_prefix_intact);
    }

    #[test]
    fn compacted_window_preserves_recent_ids_and_rebuilds_budget() {
        let _env = crate::test_env::TestEnv::new("ai_cache_compact");
        let mgr = ContextManager { keep_recent_items: 4, ..ContextManager::default() };
        let cfg = ModelProviderConfig { wire_api: WireApi::Responses, ..Default::default() };
        let tools = ToolSnapshot::new(sample_tools().into());
        let mut tr = sample_transcript_with_pairs();
        let prior = tr.shared_items();
        let mut guard = PromptCacheGuard::with_snapshot("SYS", &tools);
        assert!(guard.verify_transcript("SYS", &tools, &tr).cache_hit_eligible);
        let prior_max = prior.last().unwrap().item_id();
        let window = vec![serde_json::json!({
            "type": "compaction", "encrypted_content": "z".repeat(1024)
        })];
        let provider = MockCompactionProvider {
            remote_response: Some(Ok(CompactionResponse {
                mode: CompactionMode::RemoteResponses,
                summary_text: "summary".to_owned(),
                replacement_items: Some(vec![AgentItem::CompactionSummary {
                    id: prior_max,
                    summary_text: "summary".to_owned(),
                    response_window: Some(window.clone()),
                    compacted_items: 0,
                    estimated_tokens_before: 0,
                    estimated_tokens_after: 0,
                    mode: CompactionMode::RemoteResponses,
                }]),
                usage: TokenUsage::default(),
            })),
            stream_summary: None,
            compact_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        };
        let outcome = mgr.maybe_compact(&mut tr, &provider, CompactionOptions {
            config: &cfg,
            system_prompt: "SYS",
            tool_tokens: tools.tokens,
            previous_response_id: None,
            custom_instructions: None,
            force: true,
            keep_recent_override: None,
            deterministic_only: false,
        }, &CancelToken::new()).unwrap().unwrap();
        assert_eq!(outcome.compacted_items, prior.len() - 4);
        assert_eq!(&tr.items()[1..], &prior[outcome.compacted_items..]);
        assert_eq!(tr.items()[0], outcome.summary_item);
        let AgentItem::CompactionSummary {
            id, response_window, compacted_items, estimated_tokens_before, estimated_tokens_after, ..
        } = &outcome.summary_item else { panic!("expected remote summary") };
        assert!(*id > prior_max);
        assert_eq!(response_window.as_ref(), Some(&window));
        assert_eq!(*compacted_items, outcome.compacted_items);
        assert_eq!(*estimated_tokens_before, outcome.tokens_before);
        assert_eq!(*estimated_tokens_after, outcome.tokens_after);
        assert!(ContextManager::estimate_item_tokens(&outcome.summary_item) > 200);
        assert_eq!(outcome.tokens_after, tr.estimated_tokens("SYS", tools.tokens));
        assert_eq!(outcome.tokens_after, mgr.estimate_tokens_with_tools("SYS", &tools.definitions, tr.items()));
        guard.note_compaction();
        assert!(guard.verify_transcript("SYS", &tools, &tr).cache_hit_eligible);
        assert_eq!(guard.last_prefix_hash(), hash_item_prefix(
            &tr.items().iter().map(hash_agent_item).collect::<Vec<_>>()));
        assert!(tr.validate_tool_pairing().is_ok());
    }

    #[test]
    fn tool_snapshots_are_reused_until_registry_changes() {
        use crate::ai_runtime::skills::SkillRegistry;
        use crate::ai_runtime::tools::{register_builtin_tools, ToolRouter};
        let _env = crate::test_env::TestEnv::new("ai_cache_tools");
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let first = router.snapshot();
        assert!(Arc::ptr_eq(&first, &router.snapshot()));
        assert!(first.definitions.windows(2).all(|p| p[0].name < p[1].name));
        let tr = sample_transcript_with_pairs();
        let mut guard = PromptCacheGuard::with_snapshot("SYS", &first);
        assert!(guard.verify_transcript("SYS", &first, &tr).cache_hit_eligible);
        let tool = router.get("inspect_sheet").unwrap();
        router.register(Arc::clone(&tool));
        let second = router.snapshot();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(first.definitions, second.definitions);
        assert!(router.unregister("inspect_sheet"));
        let reduced = router.snapshot();
        assert_eq!(reduced.definitions.len() + 1, first.definitions.len());
        assert!(reduced.tokens < first.tokens);
        assert!(!guard.verify_transcript("SYS", &reduced, &tr).tools_prefix_intact);
        assert!(Arc::ptr_eq(&reduced, &router.snapshot()));
        router.register(tool);
        let restored = router.snapshot();
        assert_eq!(restored.tokens, first.tokens);
        assert_eq!(restored.definitions, first.definitions);
        assert!(guard.verify_transcript("SYS", &restored, &tr).cache_hit_eligible);
    }

    #[test]
    fn prompt_cache_guard_enforces_static_prefix_and_monotonic_tail() {
        let tools = sample_tools();
        let sys = "You are CELLAN static system prompt.";
        let mut guard = PromptCacheGuard::with_tools(sys, &tools);

        let mut tr = SessionTranscript::new();
        let id1 = tr.allocate_item_id();
        tr.append(AgentItem::UserMessage {
            id: id1,
            text: "查看表一".to_owned(),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        });

        let c1 = guard.verify_prefix_with_tools(sys, &tools, tr.items());
        assert!(c1.cache_hit_eligible);
        assert!(c1.warning.is_none());

        // Appending dynamic EnvironmentContext at the tail preserves prefix cache hit.
        let id2 = tr.allocate_item_id();
        tr.append(AgentItem::EnvironmentContext {
            id: id2,
            turn_id: 1,
            content: "[工作簿环境增量] 选区变更: A1 -> B5".to_owned(),
            revision: Some(WorkbookRevision::new(1, 2, 1)),
        });
        let c2 = guard.verify_prefix_with_tools(sys, &tools, tr.items());
        assert!(c2.cache_hit_eligible);
        assert!(c2.static_prefix_intact);
        assert!(c2.tools_prefix_intact);
        assert!(c2.transcript_prefix_intact);
        assert_eq!(c2.matched_prefix_items, 1);

        // Mutating static system prompt MUST be flagged immediately.
        let c3 = guard.verify_prefix_with_tools("MUTATED system prompt", &tools, tr.items());
        assert!(!c3.cache_hit_eligible);
        assert!(!c3.static_prefix_intact);
        assert!(c3.warning.as_deref().unwrap_or("").contains("system_prompt"));
        assert!(guard.assert_static_prefix("MUTATED system prompt", Some(&tools)).is_err());

        // Mutating tool definitions MUST be flagged immediately.
        let mut altered_tools = tools.clone();
        altered_tools[0].description = "Changed description".to_owned();
        let c4 = guard.verify_prefix_with_tools(sys, &altered_tools, tr.items());
        assert!(!c4.cache_hit_eligible);
        assert!(!c4.tools_prefix_intact);
        assert!(c4.warning.as_deref().unwrap_or("").contains("工具定义"));

        // Mutating an earlier transcript item breaks prefix invariance.
        let mut broken = tr.items().to_vec();
        if let AgentItem::UserMessage { text, .. } = &mut broken[0] {
            *text = "被篡改的历史消息".to_owned();
        }
        let c5 = guard.verify_prefix_with_tools(sys, &tools, &broken);
        assert!(!c5.cache_hit_eligible);
        assert!(!c5.transcript_prefix_intact);
        assert_eq!(c5.matched_prefix_items, 0);

        // Explicit compaction reset allows shortened transcript without false transcript alarm.
        guard.note_compaction();
        let c6 = guard.verify_prefix_with_tools(sys, &tools, &tr.items()[1..]);
        assert!(c6.cache_hit_eligible);
        assert_eq!(guard.telemetry().compaction_resets, 1);
    }

    #[test]
    fn context_manager_supports_remote_semantic_and_deterministic_compaction() {
        let cancel = CancelToken::new();
        let cfg = ModelProviderConfig {
            wire_api: WireApi::Responses,
            max_context_tokens: 512,
            ..ModelProviderConfig::default()
        };
        let mgr = ContextManager {
            max_context_tokens: 512,
            compact_trigger_ratio_pct: 50,
            keep_recent_items: 4,
        };

        // 1. Remote `/responses/compact` path
        let mut tr1 = sample_transcript_with_pairs();
        let remote_provider = MockCompactionProvider {
            remote_response: Some(Ok(CompactionResponse {
                mode: CompactionMode::RemoteResponses,
                summary_text: "远端压缩摘要：已确认客户列B、金额列E，已导出 /output/diff.xlsx".to_owned(),
                replacement_items: None,
                usage: TokenUsage {
                    input_tokens: 200,
                    cached_input_tokens: 100,
                    output_tokens: 30,
                    reasoning_tokens: 0,
                    total_tokens: 230,
                },
            })),
            stream_summary: None,
            compact_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        };
        let out1 = mgr
            .maybe_compact(
                &mut tr1,
                &remote_provider,
                CompactionOptions {
                    config: &cfg,
                    system_prompt: "static",
                    tool_tokens: 0,
                    previous_response_id: Some("resp-1"),
                    custom_instructions: None,
                    force: false,
                    keep_recent_override: None,
                    deterministic_only: false,
                },
                &cancel,
            )
            .unwrap()
            .expect("should trigger compaction");
        assert_eq!(out1.mode, CompactionMode::RemoteResponses);
        assert!(out1.tokens_after < out1.tokens_before);
        assert!(tr1.validate_tool_pairing().is_ok());
        assert_eq!(remote_provider.compact_calls.load(Ordering::SeqCst), 1);
        assert_eq!(remote_provider.stream_calls.load(Ordering::SeqCst), 0);

        // 2. Local LLM semantic summarization fallback when remote compact fails
        let mut tr2 = sample_transcript_with_pairs();
        let local_llm_provider = MockCompactionProvider {
            remote_response: Some(Err("404 not found".to_owned())),
            stream_summary: Some(
                "本地语义摘要：目标核对客户应收台账；列映射 客户名称=B、金额=E；已导出 /output/diff.xlsx；未解决 INV-009 差额 12.50"
                    .to_owned(),
            ),
            compact_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        };
        let out2 = mgr
            .maybe_compact(
                &mut tr2,
                &local_llm_provider,
                CompactionOptions {
                    config: &cfg,
                    system_prompt: "static",
                    tool_tokens: 0,
                    previous_response_id: None,
                    custom_instructions: Some("保留发票号"),
                    force: false,
                    keep_recent_override: None,
                    deterministic_only: false,
                },
                &cancel,
            )
            .unwrap()
            .expect("should trigger local llm compaction");
        assert_eq!(out2.mode, CompactionMode::LocalLlm);
        assert!(tr2.validate_tool_pairing().is_ok());
        assert_eq!(local_llm_provider.stream_calls.load(Ordering::SeqCst), 1);

        // 3. Deterministic structured fold fallback when both remote and stream fail
        let mut tr3 = sample_transcript_with_pairs();
        let offline_provider = MockCompactionProvider {
            remote_response: None,
            stream_summary: None,
            compact_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        };
        let out3 = mgr
            .maybe_compact(
                &mut tr3,
                &offline_provider,
                CompactionOptions {
                    config: &cfg,
                    system_prompt: "static",
                    tool_tokens: 0,
                    previous_response_id: None,
                    custom_instructions: None,
                    force: false,
                    keep_recent_override: None,
                    deterministic_only: false,
                },
                &cancel,
            )
            .unwrap()
            .expect("should trigger deterministic compaction");
        assert_eq!(out3.mode, CompactionMode::DeterministicFallback);
        assert!(tr3.validate_tool_pairing().is_ok());
        let AgentItem::CompactionSummary { summary_text, .. } = &tr3.items()[0] else {
            panic!("first item must be CompactionSummary");
        };
        assert!(summary_text.contains("客户应收台账"));
        assert!(summary_text.contains("/output/diff.xlsx"));
        assert!(summary_text.contains("column_mapping"));
        assert!(summary_text.contains("INV-009"));
    }

    #[test]
    fn turn_loop_guard_detects_exact_repeat_ping_pong_and_error_streaks() {
        let call_a = vec![ProviderToolCall {
            call_id: "c1".to_owned(),
            name: "inspect_sheet".to_owned(),
            arguments: serde_json::json!({"range": "A1:C10", "sheet": "Sheet1"}),
        }];
        // Same arguments with reversed key order + different call_id must hash identically!
        let call_a_reordered = vec![ProviderToolCall {
            call_id: "c99".to_owned(),
            name: "inspect_sheet".to_owned(),
            arguments: serde_json::json!({"sheet": "Sheet1", "range": "A1:C10"}),
        }];
        assert_eq!(hash_tool_batch(&call_a), hash_tool_batch(&call_a_reordered));

        // Top-level elapsed_ms is ignored, while nested user data inside value is hashed!
        let obs1 = serde_json::json!({"ok": true, "elapsed_ms": 12, "value": {"elapsed_ms": 100}});
        let obs2 = serde_json::json!({"ok": true, "elapsed_ms": 999, "value": {"elapsed_ms": 100}});
        let obs3 = serde_json::json!({"ok": true, "elapsed_ms": 999, "value": {"elapsed_ms": 200}});
        assert_eq!(
            hash_single_observation(true, &obs1),
            hash_single_observation(true, &obs2)
        );
        assert_ne!(
            hash_single_observation(true, &obs2),
            hash_single_observation(true, &obs3)
        );

        // Exact repeat: 4th round nudges, 2 more identical rounds break.
        let mut guard = TurnLoopGuard::new();
        let obs_sig = hash_single_observation(true, &obs1);
        for _ in 0..3 {
            assert_eq!(
                guard.observe_round(&call_a, false, false, obs_sig),
                LoopCheckVerdict::Continue
            );
        }
        assert!(matches!(
            guard.observe_round(&call_a_reordered, false, false, obs_sig),
            LoopCheckVerdict::Nudge(_)
        ));
        assert_eq!(
            guard.observe_round(&call_a, false, false, obs_sig),
            LoopCheckVerdict::Continue
        );
        assert!(matches!(
            guard.observe_round(&call_a, false, false, obs_sig),
            LoopCheckVerdict::Break(_)
        ));

        // Ping-pong A-B-A-B-A-B nudges on 6th round.
        let call_b = vec![ProviderToolCall {
            call_id: "b1".to_owned(),
            name: "search_cells".to_owned(),
            arguments: serde_json::json!({"query": "total"}),
        }];
        let mut pp = TurnLoopGuard::new();
        let obs_b = hash_single_observation(true, &obs3);
        for step in 0..5 {
            let verdict = if step % 2 == 0 {
                pp.observe_round(&call_a, false, false, obs_sig)
            } else {
                pp.observe_round(&call_b, false, false, obs_b)
            };
            assert_eq!(verdict, LoopCheckVerdict::Continue);
        }
        assert!(matches!(
            pp.observe_round(&call_b, false, false, obs_b),
            LoopCheckVerdict::Nudge(_)
        ));

        // Consecutive parse errors break on 4th error.
        let mut parse_guard = TurnLoopGuard::new();
        assert!(parse_guard.record_parse_error().is_ok());
        assert!(parse_guard.record_parse_error().is_ok());
        assert!(parse_guard.record_parse_error().is_ok());
        assert!(parse_guard.record_parse_error().is_err());

        // Consecutive tool error streak nudges at 3, breaks at 6.
        let mut err_guard = TurnLoopGuard::new();
        for step in 1..=6_u64 {
            let unique_call = vec![ProviderToolCall {
                call_id: format!("e{step}"),
                name: "apply_workbook_patch".to_owned(),
                arguments: serde_json::json!({"step": step}),
            }];
            let verdict = err_guard.observe_round(&unique_call, true, false, step);
            match step {
                3 => assert!(matches!(verdict, LoopCheckVerdict::Nudge(_))),
                6 => assert!(matches!(verdict, LoopCheckVerdict::Break(_))),
                _ => assert_eq!(verdict, LoopCheckVerdict::Continue),
            }
        }
    }

    #[test]
    fn environment_delta_emits_only_when_changed() {
        let mgr = ContextManager::default();
        let env1 = WorkbookEnvSnapshot {
            revision: WorkbookRevision::new(7, 1, 1),
            workbook_name: Some("账簿.xlsx".to_owned()),
            active_sheet_idx: 0,
            active_sheet_name: "Sheet1".to_owned(),
            active_sheet_identity: 10,
            selection_rect: (0, 0, 0, 0),
            selection_a1: "A1".to_owned(),
            sheet_metas: vec![SheetMetaSnapshot {
                index: 0,
                identity: 10,
                name: "Sheet1".to_owned(),
                hidden: false,
                protected: false,
                used_bounds: Some((0, 0, 9, 4)),
                cell_rev: 1,
                coord_rev: 1,
            }],
            ..WorkbookEnvSnapshot::default()
        };
        assert!(mgr.build_environment_delta_item(1, 1, None, &env1, &[]).is_some());
        assert!(mgr
            .build_environment_delta_item(2, 1, Some(&env1), &env1, &[])
            .is_none());

        let mut env2 = env1.clone();
        env2.selection_a1 = "B2:D8".to_owned();
        let delta = mgr
            .build_environment_delta_item(3, 2, Some(&env1), &env2, &[])
            .expect("selection change should emit delta");
        let AgentItem::EnvironmentContext { content, .. } = delta else {
            panic!("expected EnvironmentContext");
        };
        assert!(content.contains("A1 -> B2:D8"));

        // Pure cell-write revision ticks (revision_gen, wb_epoch, cell_rev, used_bounds)
        // must NOT emit noisy trailing EnvironmentContext messages.
        let mut env_rev_only = env2.clone();
        env_rev_only.revision.revision_gen += 5;
        env_rev_only.revision.wb_epoch += 1;
        env_rev_only.sheet_metas.push(crate::ai_runtime::traits::SheetMetaSnapshot {
            index: 0,
            identity: 10,
            name: "Sheet1".to_owned(),
            hidden: false,
            protected: false,
            used_bounds: Some((0, 0, 10, 4)),
            cell_rev: 1,
            coord_rev: 1,
        });
        let mut env_rev_only_after = env_rev_only.clone();
        env_rev_only_after.revision.revision_gen += 1;
        env_rev_only_after.sheet_metas[0].cell_rev += 7;
        env_rev_only_after.sheet_metas[0].used_bounds = Some((0, 0, 20, 4));
        assert!(
            mgr.build_environment_delta_item(4, 2, Some(&env_rev_only), &env_rev_only_after, &[])
                .is_none(),
            "pure cell revision / used_bounds ticks must not emit EnvironmentContext delta"
        );

        // Semantic sheet change (e.g., protection flag or sheet rename) MUST still emit a delta.
        let mut env_protected = env_rev_only_after.clone();
        env_protected.sheet_metas[0].protected = true;
        assert!(
            mgr.build_environment_delta_item(5, 2, Some(&env_rev_only_after), &env_protected, &[])
                .is_some(),
            "semantic sheet metadata change must emit EnvironmentContext delta"
        );
    }

    #[test]
    fn m19_estimate_item_tokens_counts_images_and_compaction_strips_historical_base64() {
        let img = ImageAttachment {
            mime_type: "image/png".to_owned(),
            base64_data: "A".repeat(256 * 1024),
            label: "ledger_shot.png".to_owned(),
        };
        let msg_no_img = AgentItem::UserMessage {
            id: 1,
            text: "分析图表".to_owned(),
            attachments: Vec::new(),
            images: Vec::new(),
            steered: false,
        };
        let msg_with_img = AgentItem::UserMessage {
            id: 1,
            text: "分析图表".to_owned(),
            attachments: Vec::new(),
            images: vec![img.clone()],
            steered: false,
        };
        let tok_plain = ContextManager::estimate_item_tokens(&msg_no_img);
        let tok_img = ContextManager::estimate_item_tokens(&msg_with_img);
        assert!(
            tok_img >= tok_plain + 1_500,
            "multimodal image must add significant token weight: plain={tok_plain}, img={tok_img}"
        );

        // Multi-turn transcript with historical Turn 1 image + Turn 2 image + Turn 3 follow-up:
        // Compaction must fold older turns AND strip historical Base64 from retained items while
        // preserving the latest turn's image if present.
        let mut tr = SessionTranscript::new();
        tr.append(AgentItem::UserMessage {
            id: 1,
            text: "第一轮看图".to_owned(),
            attachments: Vec::new(),
            images: vec![img.clone()],
            steered: false,
        });
        tr.append(AgentItem::AssistantMessage {
            id: 2,
            text: "已查看第一张图".to_owned(),
            phase: None,
        });
        tr.append(AgentItem::UserMessage {
            id: 3,
            text: "第二轮再看图".to_owned(),
            attachments: Vec::new(),
            images: vec![ImageAttachment {
                label: "receipt2.png".to_owned(),
                ..img.clone()
            }],
            steered: false,
        });
        tr.append(AgentItem::AssistantMessage {
            id: 4,
            text: "已查看第二张图".to_owned(),
            phase: None,
        });
        tr.append(AgentItem::UserMessage {
            id: 5,
            text: "第三轮汇总金额".to_owned(),
            attachments: Vec::new(),
            images: vec![ImageAttachment {
                label: "current_turn.png".to_owned(),
                ..img
            }],
            steered: false,
        });

        let mgr = ContextManager {
            max_context_tokens: 4_000,
            compact_trigger_ratio_pct: 50,
            keep_recent_items: 4,
        };
        let provider = MockCompactionProvider {
            remote_response: None,
            stream_summary: None,
            compact_calls: AtomicUsize::new(0),
            stream_calls: AtomicUsize::new(0),
        };
        let cfg = ModelProviderConfig::default();
        let outcome = mgr
            .maybe_compact(
                &mut tr,
                &provider,
                CompactionOptions {
                    config: &cfg,
                    system_prompt: "SYS",
                    tool_tokens: 0,
                    previous_response_id: None,
                    custom_instructions: None,
                    force: false,
                    keep_recent_override: None,
                    deterministic_only: true,
                },
                &CancelToken::new(),
            )
            .unwrap()
            .expect("image token budget must trigger compaction");
        assert!(outcome.tokens_after < outcome.tokens_before);

        // Retained Turn 2 (id=3) must have its historical Base64 stripped with a placeholder note,
        // while current Turn 3 (id=5) keeps its image intact.
        for item in tr.items() {
            if let AgentItem::UserMessage { id, text, images, .. } = item {
                if *id == 3 {
                    assert!(images.is_empty(), "historical turn 2 image Base64 must be stripped");
                    assert!(text.contains("receipt2.png"), "placeholder must mention label: {text}");
                } else if *id == 5 {
                    assert_eq!(images.len(), 1, "current turn 3 image must stay attached");
                }
            }
        }
    }
}

#[cfg(test)]
mod m5p2a_r;
