use super::*;
use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::mpsc::TryRecvError;

const HISTORY_TURNS: usize = 12;
const HISTORY_BYTES: usize = 48 * 1024;
const OBSERVATION_BYTES: usize = 16 * 1024;
const DISPLAY_TURNS: usize = 50;

// Unbounded-round harness guardrails (inspired by Claude Code / Codex CLI / Gemini CLI / OpenHands):
// No fixed ceiling on productive rounds; protect against stuck loops & context overflow instead.
const MAX_CONSECUTIVE_PARSE_ERRORS: usize = 4;
const TOOL_ERROR_NUDGE_STREAK: usize = 3;
const MAX_CONSECUTIVE_TOOL_ERRORS: usize = 6;
const EXACT_LOOP_NUDGE_REPEATS: usize = 4;
const EXACT_LOOP_STOP_AFTER_NUDGE: usize = 2;
const PING_PONG_WINDOW: usize = 6;
const RECENT_ROUNDS_CAP: usize = 12;

// Proactive & reactive in-turn context compaction budgets.
const TURN_CONTEXT_BUDGET_BYTES: usize = 160 * 1024;
const KEEP_RECENT_TOOL_ROUNDS: usize = 8;
const COMPACTED_TOOL_BYTES: usize = 320;
const COMPACTED_ASSISTANT_BYTES: usize = 400;
const MAX_OVERFLOW_COMPACTIONS: usize = 3;
const FOLD_SUMMARY_MARKER: &str = "[较早推理轮次已自动折叠摘要]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RoundFingerprint {
    batch_sig: u64,
    obs_sig: u64,
    mutated: bool,
    all_failed: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum LoopVerdict {
    Continue,
    Nudge(&'static str),
    Break(String),
}

#[derive(Default)]
struct TurnGuard {
    consecutive_parse_errors: usize,
    consecutive_tool_errors: usize,
    recent_rounds: VecDeque<RoundFingerprint>,
    loop_nudged: bool,
    rounds_since_loop_nudge: usize,
    cur_batch_hash: u64,
    cur_obs_hash: u64,
    cur_tool_count: usize,
    cur_success_count: usize,
    cur_error_count: usize,
    cur_start_doc_gen: u64,
}

fn hash_canonical_json(value: &JsonValue, hasher: &mut DefaultHasher) {
    match value {
        JsonValue::Null => 0u8.hash(hasher),
        JsonValue::Bool(b) => {
            1u8.hash(hasher);
            b.hash(hasher);
        }
        JsonValue::Number(n) => {
            2u8.hash(hasher);
            n.to_string().hash(hasher);
        }
        JsonValue::String(s) => {
            3u8.hash(hasher);
            s.hash(hasher);
        }
        JsonValue::Array(items) => {
            4u8.hash(hasher);
            items.len().hash(hasher);
            for item in items {
                hash_canonical_json(item, hasher);
            }
        }
        JsonValue::Object(map) => {
            5u8.hash(hasher);
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            keys.len().hash(hasher);
            for key in keys {
                key.hash(hasher);
                hash_canonical_json(&map[key], hasher);
            }
        }
    }
}

impl TurnGuard {
    fn note_parse_error(&mut self) -> Result<(), String> {
        self.consecutive_parse_errors += 1;
        if self.consecutive_parse_errors >= MAX_CONSECUTIVE_PARSE_ERRORS {
            Err(format!(
                "连续 {MAX_CONSECUTIVE_PARSE_ERRORS} 轮工具调用格式解析失败，已自动中止以防死循环。"
            ))
        } else {
            Ok(())
        }
    }

    fn begin_batch(&mut self, calls: &[WireToolCall], doc_gen: u64) {
        self.consecutive_parse_errors = 0;
        let mut h = DefaultHasher::new();
        calls.len().hash(&mut h);
        for call in calls {
            call.spec.name.hash(&mut h);
            hash_canonical_json(&call.spec.arguments, &mut h);
        }
        self.cur_batch_hash = h.finish();
        self.cur_obs_hash = 0;
        self.cur_tool_count = 0;
        self.cur_success_count = 0;
        self.cur_error_count = 0;
        self.cur_start_doc_gen = doc_gen;
    }

    fn note_observation(&mut self, is_err: bool, content: &(impl Hash + ?Sized)) {
        let mut h = DefaultHasher::new();
        self.cur_obs_hash.hash(&mut h);
        self.cur_tool_count.hash(&mut h);
        content.hash(&mut h);
        self.cur_obs_hash = h.finish();
        self.cur_tool_count += 1;
        if is_err {
            self.cur_error_count += 1;
        } else {
            self.cur_success_count += 1;
        }
    }

    fn is_repeating_tail(&self, repeats: usize) -> bool {
        let n = self.recent_rounds.len();
        if n < repeats {
            return false;
        }
        let last = self.recent_rounds[n - 1];
        self.recent_rounds
            .iter()
            .skip(n - repeats)
            .all(|r| r.batch_sig == last.batch_sig && r.obs_sig == last.obs_sig)
    }

    fn is_ping_pong_tail(&self) -> bool {
        let n = self.recent_rounds.len();
        if n < PING_PONG_WINDOW {
            return false;
        }
        let slice_start = n - PING_PONG_WINDOW;
        let a = self.recent_rounds[slice_start];
        let b = self.recent_rounds[slice_start + 1];
        if a.batch_sig == b.batch_sig && a.obs_sig == b.obs_sig {
            return false;
        }
        for offset in 0..PING_PONG_WINDOW {
            let r = self.recent_rounds[slice_start + offset];
            if r.mutated {
                return false;
            }
            let expected = if offset % 2 == 0 { a } else { b };
            if r.batch_sig != expected.batch_sig || r.obs_sig != expected.obs_sig {
                return false;
            }
        }
        true
    }

    fn finish_batch(&mut self, doc_gen: u64) -> LoopVerdict {
        let mutated = doc_gen != self.cur_start_doc_gen;
        let all_failed =
            self.cur_tool_count > 0 && self.cur_success_count == 0 && self.cur_error_count > 0;
        let fp = RoundFingerprint {
            batch_sig: self.cur_batch_hash,
            obs_sig: self.cur_obs_hash,
            mutated,
            all_failed,
        };
        if all_failed {
            self.consecutive_tool_errors += 1;
        } else {
            self.consecutive_tool_errors = 0;
        }
        if self.consecutive_tool_errors >= MAX_CONSECUTIVE_TOOL_ERRORS {
            return LoopVerdict::Break(format!(
                "连续 {MAX_CONSECUTIVE_TOOL_ERRORS} 轮工具执行均报错且未恢复，已自动中止以防死循环。"
            ));
        }
        let prev = self.recent_rounds.back().copied();
        self.recent_rounds.push_back(fp);
        while self.recent_rounds.len() > RECENT_ROUNDS_CAP {
            self.recent_rounds.pop_front();
        }

        if self.loop_nudged {
            self.rounds_since_loop_nudge += 1;
            let same_as_prev =
                prev.is_some_and(|p| p.batch_sig == fp.batch_sig && p.obs_sig == fp.obs_sig);
            if mutated && !same_as_prev {
                // Model broke out of the loop and made genuine workbook progress.
                self.loop_nudged = false;
                self.rounds_since_loop_nudge = 0;
                return LoopVerdict::Continue;
            }
            let still_repeating =
                self.is_repeating_tail(EXACT_LOOP_STOP_AFTER_NUDGE) || self.is_ping_pong_tail();
            if self.rounds_since_loop_nudge >= EXACT_LOOP_STOP_AFTER_NUDGE && still_repeating {
                return LoopVerdict::Break(
                    "检测到 AI 在纠偏后仍连续重复相同无进展操作，已自动中止以防死循环。".into(),
                );
            }
            if self.rounds_since_loop_nudge >= 2 && !same_as_prev && !still_repeating && !all_failed
            {
                self.loop_nudged = false;
                self.rounds_since_loop_nudge = 0;
            }
            return LoopVerdict::Continue;
        }

        if self.is_repeating_tail(EXACT_LOOP_NUDGE_REPEATS) || self.is_ping_pong_tail() {
            self.loop_nudged = true;
            self.rounds_since_loop_nudge = 0;
            return LoopVerdict::Nudge(
                "[程序提示] 检测到最近多轮在重复相同工具调用且没有新的结果变化。请勿继续重复查询，直接基于已有信息执行下一步修改或汇总回复用户。",
            );
        }

        if self.consecutive_tool_errors == TOOL_ERROR_NUDGE_STREAK {
            return LoopVerdict::Nudge(
                "[程序提示] 已连续多轮工具执行报错，请先核对工作表名、单元格坐标或参数格式后再试；若确实受阻，请直接向用户说明原因。",
            );
        }

        LoopVerdict::Continue
    }
}

fn messages_byte_len(messages: &[JsonValue]) -> usize {
    messages
        .iter()
        .map(|m| {
            let mut n = 24usize;
            if let Some(s) = m["content"].as_str() {
                n += s.len();
            }
            if let Some(s) = m.get("reasoning_content").and_then(|v| v.as_str()) {
                n += s.len();
            }
            if let Some(calls) = m.get("tool_calls") {
                n += calls.to_string().len();
            }
            n
        })
        .sum()
}

fn partition_turn_groups(messages: &[JsonValue], start: usize) -> Vec<std::ops::Range<usize>> {
    let mut groups = Vec::new();
    let mut i = start.min(messages.len());
    while i < messages.len() {
        let g_start = i;
        if messages[i]["role"] == "assistant" && messages[i].get("tool_calls").is_some() {
            i += 1;
            while i < messages.len() && messages[i]["role"] == "tool" {
                i += 1;
            }
            if i < messages.len()
                && messages[i]["role"] == "user"
                && messages[i]["content"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("[程序提示]"))
            {
                i += 1;
            }
        } else if messages[i]["role"] == "assistant"
            && i + 1 < messages.len()
            && messages[i + 1]["role"] == "user"
        {
            i += 2;
        } else {
            i += 1;
        }
        groups.push(g_start..i);
    }
    groups
}

fn compact_tool_observation_content(raw: &str) -> Option<String> {
    if raw.len() <= COMPACTED_TOOL_BYTES {
        return None;
    }
    let compacted = match serde_json::from_str::<JsonValue>(raw) {
        Ok(JsonValue::Object(map)) => {
            let mut stub = serde_json::Map::new();
            stub.insert("compacted".into(), json!(true));
            for key in ["ok", "sheet", "range", "status", "error", "written", "count", "has_more", "batch", "schedule", "matched", "compared", "error_code", "session_reset"] {
                if let Some(v) = map.get(key) {
                    let s = v.to_string();
                    if key=="schedule" {
                        stub.insert(key.into(),json!({"completed":v["completed"],"total":v["total"],"next_start":v["next_start"],
                            "check_partial_effects":v["check_partial_effects"]}));
                    } else if s.len() <= 140 {
                        stub.insert(key.into(), v.clone());
                    } else if let Some(text) = v.as_str() {
                        stub.insert(key.into(), json!(bounded(text.to_owned(), 120)));
                    }
                }
            }
            if let Some(check) = map.get("business_check") {
                stub.insert("business_check".into(), json!({"issues":check["issues"],"needs_review":check["needs_review"]}));
            }
            for key in ["ledger_check", "combine_check"] {
                if let Some(v) = map.get(key) {
                    stub.insert(key.into(), json!({"rows":v["rows"],"issues":v["issues"],
                        "report_verified":v["report_verified"],"stale":v["stale"],"failed":v["failed"]}));
                }
            }
            if stub.len() <= 1 {
                stub.insert("preview".into(), json!(bounded(raw.to_owned(), 200)));
            }
            JsonValue::Object(stub).to_string()
        }
        _ => json!({"compacted": true, "preview": bounded(raw.to_owned(), 200)}).to_string(),
    };
    (compacted.len() < raw.len()).then_some(compacted)
}

fn is_fold_checkpoint_group(messages: &[JsonValue], range: &std::ops::Range<usize>) -> bool {
    range.len() == 2
        && messages[range.start]["role"] == "assistant"
        && messages[range.start]["content"]
            .as_str()
            .is_some_and(|s| s.starts_with(FOLD_SUMMARY_MARKER))
}

fn compact_turn_messages(
    messages: &mut Vec<JsonValue>,
    turn_start_idx: &mut usize,
    folded_rounds: &mut usize,
    folded_tool_counts: &mut std::collections::BTreeMap<String, usize>,
    budget_bytes: usize,
    keep_recent_groups: usize,
    tool_logs: &[String],
    allow_drop_history: bool,
) -> bool {
    let before = messages_byte_len(messages);
    if before <= budget_bytes {
        return false;
    }

    // Tier 0 (emergency overflow only): drop oldest cross-turn wire_history pairs before
    // folding the active turn's own working steps.
    if allow_drop_history {
        while messages_byte_len(messages) > budget_bytes && *turn_start_idx > 2 {
            // messages[0] is system; messages[turn_start_idx - 1] is the active turn's user prompt.
            if messages.len() >= 3
                && messages[1]["role"] == "user"
                && messages[2]["role"] == "assistant"
            {
                messages.drain(1..3);
                *turn_start_idx -= 2;
            } else {
                break;
            }
        }
    }

    let groups = partition_turn_groups(messages, *turn_start_idx);
    let protected = keep_recent_groups.min(groups.len());
    let compactable_end = groups.len().saturating_sub(protected);

    // Tier 1: strip bulky `reasoning_content` from older assistant tool-call turns.
    for group in &groups[..compactable_end] {
        if messages_byte_len(messages) <= budget_bytes {
            break;
        }
        for msg in &mut messages[group.clone()] {
            if msg["role"] == "assistant"
                && let Some(obj) = msg.as_object_mut()
            {
                obj.remove("reasoning_content");
            }
        }
    }

    // Tier 2: micro-compact bulky tool observations & verbose assistant preambles in older groups
    // while keeping every assistant(tool_calls) <-> tool(tool_call_id) pair 100% intact.
    for group in &groups[..compactable_end] {
        if messages_byte_len(messages) <= budget_bytes {
            break;
        }
        if is_fold_checkpoint_group(messages, group) {
            continue;
        }
        for msg in &mut messages[group.clone()] {
            if msg["role"] == "tool"
                && let Some(raw) = msg["content"].as_str()
                && let Some(stub) = compact_tool_observation_content(raw)
            {
                msg["content"] = json!(stub);
            } else if msg["role"] == "assistant"
                && msg.get("tool_calls").is_some()
                && let Some(raw) = msg["content"].as_str()
                && raw.len() > COMPACTED_ASSISTANT_BYTES
            {
                msg["content"] = json!(bounded(raw.to_owned(), 280));
            }
        }
    }

    // Tier 3: if still above budget (e.g. 100+ rounds or small-window model overflow),
    // fold the oldest groups into a single strict-alternation checkpoint pair.
    if messages_byte_len(messages) > budget_bytes && compactable_end >= 1 {
        let mut fold_end = 0usize;
        let mut removed_bytes = 0usize;
        let excess = messages_byte_len(messages).saturating_sub(budget_bytes);
        let target_cut = excess + (budget_bytes / 6).max(2048);
        for (idx, group) in groups[..compactable_end].iter().enumerate() {
            let group_bytes = messages_byte_len(&messages[group.clone()]);
            fold_end = idx + 1;
            if !is_fold_checkpoint_group(messages, group) {
                removed_bytes += group_bytes;
                if removed_bytes >= target_cut {
                    break;
                }
            }
        }
        // Only fold if at least one non-checkpoint group is included.
        let has_real_group = groups[..fold_end]
            .iter()
            .any(|g| !is_fold_checkpoint_group(messages, g));
        if has_real_group {
            for group in &groups[..fold_end] {
                if is_fold_checkpoint_group(messages, group) {
                    continue;
                }
                *folded_rounds += 1;
                for msg in &messages[group.clone()] {
                    if let Some(calls) = msg["tool_calls"].as_array() {
                        for call in calls {
                            if let Some(name) = call["function"]["name"].as_str() {
                                *folded_tool_counts.entry(name.to_owned()).or_insert(0) += 1;
                            }
                        }
                    }
                }
            }
            let summary_tools = folded_tool_counts
                .iter()
                .map(|(name, count)| format!("{name}×{count}"))
                .collect::<Vec<_>>()
                .join("、");
            let mut summary = format!(
                "{FOLD_SUMMARY_MARKER}\n已自动折叠本任务较早的 {} 轮交互以保留上下文空间。",
                *folded_rounds
            );
            if !summary_tools.is_empty() {
                summary.push_str(&format!("\n累计工具调用：{summary_tools}。"));
            }
            let recent_log_tail: Vec<&str> = tool_logs
                .iter()
                .rev()
                .skip(keep_recent_groups)
                .take(8)
                .map(String::as_str)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if !recent_log_tail.is_empty() {
                summary.push_str("\n部分较早操作记录：\n- ");
                summary.push_str(&recent_log_tail.join("\n- "));
            }
            let splice_start = groups[0].start;
            let splice_end = groups[fold_end - 1].end;
            let checkpoint = [
                json!({"role": "assistant", "content": bounded(summary, 2048)}),
                json!({
                    "role": "user",
                    "content": "[程序提示] 上文已自动折叠较早的工具交互以节省上下文空间，已完成的工作簿修改全部保留。请基于当前工作簿状态与后续工具记录继续完成任务。"
                }),
            ];
            messages.splice(splice_start..splice_end, checkpoint);
        }
    }

    messages_byte_len(messages) < before
}

type Rect = (u32, u32, u32, u32);

/// The sheet and selection the model was told about. Omitted tool targets resolve here,
/// so moving the selection while the model works does not redirect its edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct AiView {
    sheet: u64,
    rect: Rect,
}

struct FootprintSnap {
    sheet: sheetcore::model::Sheet,
    styles: sheetcore::style::StyleTable,
    calculated: bool,
    date_1904: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum FootprintTarget {
    /// 矩形选区（或可精确合并为无空洞矩形的批量写入）
    Rect(Rect),
    /// 同一工作表上离散批量 `set_cells` 的有序去重坐标集合（零误报冲突，共享单份快照）
    Cells(Vec<(u32, u32)>),
}

impl FootprintTarget {
    fn label(&self) -> String {
        match self {
            Self::Rect((r1, c1, r2, c2)) => range_label((*r1, *c1), (*r2, *c2)),
            Self::Cells(coords) => {
                let Some(&(mut r1, mut c1)) = coords.first() else {
                    return String::new();
                };
                let (mut r2, mut c2) = (r1, c1);
                for &(r, c) in coords.iter().skip(1) {
                    r1 = r1.min(r);
                    c1 = c1.min(c);
                    r2 = r2.max(r);
                    c2 = c2.max(c);
                }
                range_label((r1, c1), (r2, c2))
            }
        }
    }
}

/// A confirmation protects the inputs. Once a tool reports values, its calculated
/// values and number formats also belong to the observation.
struct Footprint {
    sheet: u64,
    target: FootprintTarget,
    values: bool,
    hash: Option<u64>,
    snap: std::cell::RefCell<Option<(Option<u64>, std::rc::Rc<FootprintSnap>)>>,
}

use super::sheet_results::SheetBandSearchCache;

enum ReadCache {
    None,
    Profile {
        version: sheetcore::store::CellVersion,
        style_rev: u64,
        date_1904: bool,
        default_format: String,
        token: u64,
    },
    Search {
        prepared: super::sheet_results::PreparedSearchQuery,
        sheets: Vec<SheetBandSearchCache>,
    },
    Overview {
        wb_path: Option<std::path::PathBuf>,
        date_1904: bool,
        calc_pending: bool,
        default_format: String,
        sheet_revs: Vec<(u64, String, sheetcore::store::CellVersion, u64, u32, u32)>,
        hash: u64,
    },
    EvalPreview {
        sheet_id: u64,
        sheet_ver: sheetcore::store::CellVersion,
        styles_rev: u64,
        date_1904: bool,
        precision_as_displayed: bool,
        default_format: String,
        hash: u64,
    },
}

struct ReadObservation {
    call: ToolCallSpec,
    sheet: Option<u64>,
    hash: Option<u64>,
    cache: std::cell::RefCell<ReadCache>,
}

type SandboxWorkerOutcome = Result<
    (
        crate::ai_sandbox::SandboxResult,
        crate::ai_sandbox::host_ops::StagedWorkbookPatch,
    ),
    crate::ai_sandbox::SandboxError,
>;

#[path = "ai_agent/execution.rs"]
mod execution;
#[path = "ai_agent/schedule.rs"]
pub(super) mod schedule;
#[cfg(test)]
#[path = "ai_agent/schedule_tests.rs"]
mod schedule_tests;
#[path = "ai_agent/python_run.rs"]
mod python_run;
#[path = "ai_agent/room_receipt.rs"]
mod room_receipt;
use room_receipt::RoomEdit;
pub(super) use python_run::{PythonExports, PythonReport};
use python_run::{PythonSnapshot, SnapshotRequest};

struct SandboxJobResult {
    elapsed_ms: u64,
    image_bytes: usize,
    proofs: Result<Vec<(std::path::PathBuf,String)>,String>,
    report: PythonReport,
    snapshot: Option<Box<sheetcore::Workbook>>,
    outcome: SandboxWorkerOutcome,
    session: Option<crate::ai_sandbox::SandboxSession>,
}

struct PendingSandboxJob {
    snapshot_requests: mpsc::Receiver<SnapshotRequest>,
    rx: mpsc::Receiver<SandboxJobResult>,
    cancel: crate::ai_sandbox::SandboxCancel,
    progress: Arc<crate::ai_sandbox::SandboxProgress>,
}

pub(crate) fn format_sandbox_progress(
    snap: &crate::ai_sandbox::SandboxProgressSnapshot,
) -> String {
    let secs = snap.elapsed_ms as f64 / 1000.0;
    let mut parts = Vec::with_capacity(3);
    if snap.images_inserted > 0 {
        parts.push(format!("已插图 {} 张", snap.images_inserted));
    }
    if snap.cells_written > 0 {
        parts.push(format!("已写 {} 格", snap.cells_written));
    }
    if snap.files_exported > 0 {
        parts.push(format!("已导出 {} 个文件", snap.files_exported));
    }
    if !parts.is_empty() {
        format!("沙箱执行中 ({secs:.1}s)：{}", parts.join(" · "))
    } else if snap.host_calls > 0 {
        format!("沙箱执行中 ({secs:.1}s)：已执行 {} 次宿主调用", snap.host_calls)
    } else {
        format!("正在隔离沙箱中执行脚本 ({secs:.1}s)…")
    }
}

/// Extracts a concise single-line diagnostic tail from a host-path-scrubbed sandbox error
/// so failed tool steps surface the root cause directly in the AI timeline & hover tooltip.
pub(crate) fn concise_sandbox_error_snippet(msg: &str) -> String {
    let tail = msg
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .trim();
    if tail.is_empty() {
        return String::new();
    }
    let clean: String = tail.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = clean.chars();
    let snippet: String = chars.by_ref().take(90).collect();
    if chars.next().is_some() {
        format!("{snippet}…")
    } else {
        snippet
    }
}

fn contains_ident(haystack: &str, ident: &str) -> bool {
    let bytes = haystack.as_bytes();
    let needle = ident.as_bytes();
    if needle.is_empty() || needle.len() > bytes.len() {
        return false;
    }
    let is_ident_char = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(ident) {
        let abs = start + rel;
        let before_ok = abs == 0 || !is_ident_char(bytes[abs - 1]);
        let after = abs + needle.len();
        let after_ok = after == bytes.len() || !is_ident_char(bytes[after]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn contains_ident_ci(haystack_lower: &str, ident_lower: &str) -> bool {
    contains_ident(haystack_lower, ident_lower)
}

fn error_line_for<'a>(err_msg: &'a str, marker: &str) -> Option<&'a str> {
    err_msg.lines().rev().find(|line| line.contains(marker))
}

const STDLIB_NAME_ERROR_HINTS: &[(&str, &str)] = &[
    (
        "os",
        "请在脚本顶部显式添加 `import os`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "pathlib",
        "请在脚本顶部显式添加 `import pathlib` 或 `from pathlib import Path`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "Path",
        "请在脚本顶部显式添加 `from pathlib import Path`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "re",
        "请在脚本顶部显式添加 `import re`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "json",
        "请在脚本顶部显式添加 `import json`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "csv",
        "请在脚本顶部显式添加 `import csv`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "decimal",
        "请在脚本顶部显式添加 `import decimal` 或 `from decimal import Decimal`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "Decimal",
        "请在脚本顶部显式添加 `from decimal import Decimal`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "math",
        "请在脚本顶部显式添加 `import math`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "datetime",
        "请在脚本顶部显式添加 `import datetime`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "collections",
        "请在脚本顶部显式添加 `import collections`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "itertools",
        "请在脚本顶部显式添加 `import itertools`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "fnmatch",
        "请在脚本顶部显式添加 `import fnmatch`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "statistics",
        "请在脚本顶部显式添加 `import statistics`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "random",
        "请在脚本顶部显式添加 `import random`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
    (
        "time",
        "请在脚本顶部显式添加 `import time`（会话首次运行或超时/重置后需重新导入标准库）。",
    ),
];

/// Returns an actionable steering hint for the LLM when a `run_python` failure
/// matches a known recoverable sandbox caveat (missing stdlib import, Monty 1.7.0
/// syntax/API gap, missing third-party library, timeout, or virtual path rule).
pub(crate) fn sandbox_error_steering_hint(err_msg: &str) -> Option<&'static str> {
    if err_msg.contains("TimeoutError")
        || err_msg.contains("超时")
        || err_msg.contains("超过总时长上限")
        || err_msg.contains("time limit exceeded")
    {
        return Some(
            "脚本触发超时（沙箱会话已自动重置，下次需重新 import 标准库）。扫描多层目录请一次调用 list_files('/input', recursive=True, include_dirs=True)，大目录用 list_files_page 按 next_offset 续查；批量插图请改用 wb_insert_images 每次分批 50~100 张，避免在大循环里逐张调用 wb_insert_image。",
        );
    }

    if err_msg.contains("PermissionError")
        && (err_msg.contains("/files") || err_msg.contains("/output"))
    {
        return Some(
            "虚拟路径说明：/files 仅在用户附带了单个文件时包含对应文件（附带的文件夹挂载在 /input、/input_2…）；/output 为仅新建导出目录，只能通过 export_new_xlsx / export_filtered_xlsx / export_sheet_image 或业务函数的 report 参数写入，不能通过 os/pathlib 直接读写或列举。",
        );
    }

    if let Some(line) = error_line_for(err_msg, "ModuleNotFoundError")
        .or_else(|| error_line_for(err_msg, "ImportError"))
    {
        let lower = line.to_ascii_lowercase();
        if contains_ident_ci(&lower, "glob") {
            return Some(
                "沙箱未内置 glob 模块；遍历目录与筛选文件请优先一次调用 list_files('/input', recursive=True, include_dirs=True)，大目录用 list_files_page 按 next_offset 续查，或使用 from pathlib import Path 后调用 Path('/input').rglob(...)。",
            );
        }
        if ["pil", "pillow", "cv2", "imageio"]
            .iter()
            .any(|m| contains_ident_ci(&lower, m))
        {
            return Some(
                "沙箱未安装 PIL/Pillow/cv2/imageio 等第三方图像库；请直接使用内置宿主函数 image_info(virtual_path) 读取图片尺寸，并用 wb_insert_images(items, ...) 或 wb_insert_image(...) 插入表格。",
            );
        }
        if ["openpyxl", "pandas", "xlrd"]
            .iter()
            .any(|m| contains_ident_ci(&lower, m))
        {
            return Some(
                "沙箱未安装 openpyxl/pandas/xlrd 等第三方表格库；请直接使用内置宿主函数 read_table 读取外部表格，用 wb_read_range / wb_set_cells 读写当前工作簿，用 export_new_xlsx / export_filtered_xlsx 导出到 /output。",
            );
        }
        if ["io", "shutil", "mimetypes"]
            .iter()
            .any(|m| contains_ident_ci(&lower, m))
        {
            return Some(
                "沙箱未内置 io/shutil/mimetypes 模块；请直接使用字符串/列表处理（如 csv.reader(text.splitlines())）并配合内置宿主函数 read_text / list_files（每项已含 ext 扩展名）。",
            );
        }
    }

    if let Some(line) = error_line_for(err_msg, "NotImplementedError") {
        let lower = line.to_ascii_lowercase();
        if contains_ident_ci(&lower, "yield") {
            return Some(
                "沙箱暂不支持生成器语法 yield；请改为先收集到 list（例如 items = []; items.append(...)）再返回或遍历。",
            );
        }
        if contains_ident_ci(&lower, "del") || contains_ident_ci(&lower, "delete") {
            return Some(
                "沙箱暂不支持 del 语句；删除字典键请改用 dict.pop(k, None)，移除列表元素请改用切片或列表推导式。",
            );
        }
    }

    if let Some(line) = error_line_for(err_msg, "AttributeError") {
        if ["relative_to", "is_relative_to", "parents"]
            .iter()
            .any(|attr| contains_ident(line, attr))
        {
            return Some(
                "沙箱内 pathlib.Path 暂不支持 relative_to / is_relative_to / parents；请改用 os.path.relpath(str(p), '/input') 或 str(p).removeprefix('/input/')。",
            );
        }
    }

    if let Some(line) = error_line_for(err_msg, "NameError") {
        let after = line.split_once("NameError").map_or(line, |(_, tail)| tail);
        for &(ident, hint) in STDLIB_NAME_ERROR_HINTS {
            if contains_ident(after, ident) {
                return Some(hint);
            }
        }
    }

    None
}

impl Drop for PendingSandboxJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct PythonPreflight {
    rx: mpsc::Receiver<Result<BTreeSet<String>, String>>,
    cancel: crate::ai_sandbox::SandboxCancel,
    revision: (u64, u64, u64),
    started: std::time::Instant,
    mounts: Vec<std::path::PathBuf>,
}

impl Drop for PythonPreflight {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

pub(super) fn preflight_error(error: &str) -> (String, JsonValue) {
    let error: String = error.chars().take(1024).collect();
    let hint = (error.starts_with("ModuleNotFoundError:") || error.starts_with("NotImplementedError"))
        .then(|| sandbox_error_steering_hint(&error)).flatten()
        .unwrap_or("请按预检错误修正脚本并重新提交，未执行任何 Python 操作。");
    (format!("脚本预检未通过：{error}"),
        json!({"ok":false,"error_code":"python_preflight","error":error,"hint":hint,"executed":false}))
}

struct FillFormulaPrepJob {
    rx: mpsc::Receiver<Option<sheet_results::PreparedFillFormulaRange>>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    expected_revision: (u64, u64, u64),
    sheet_id: u64,
    started: std::time::Instant,
}

impl Drop for FillFormulaPrepJob {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

struct StyleRangePrepJob {
    rx: mpsc::Receiver<Option<sheet_results::PreparedStyleRange>>,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    expected_revision: (u64, u64, u64),
    sheet_id: u64,
    expected_has_net: bool,
    started: std::time::Instant,
}

impl Drop for StyleRangePrepJob {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

enum PendingCalculation {
    Preflight { call: WireToolCall, job: PythonPreflight },
    Schedule { job: AiToolCalculation },
    ScheduleLoad { call: WireToolCall },
    ScheduleRecover,
    ScheduleIo,
    FillFormulaPrep {
        call: WireToolCall,
        sheet: Option<u64>,
        job: FillFormulaPrepJob,
    },
    StyleRangePrep {
        call: WireToolCall,
        sheet: Option<u64>,
        job: StyleRangePrepJob,
    },
    PrepareObject { job: AiToolCalculation },
    Tool {
        call: WireToolCall,
        sheet: Option<u64>,
        sheet_revs: Vec<(u64, String, u64)>,
        job: AiToolCalculation,
    },
    WriteBatch {
        calls: Vec<(WireToolCall, Option<u64>)>,
        sheet_revs: Vec<(u64, String, u64)>,
        job: AiToolCalculation,
    },
    Validate { action: TurnAction, job: AiToolCalculation },
    Structure {
        call: WireToolCall,
        label: String,
        result: JsonValue,
        receipt: workbook_commands::StructureReceipt,
        stop_after_receipt: bool,
    },
    Reorder {
        call: WireToolCall,
        sheet_id: u64,
        gate: crate::bg_gate::CoordGate,
        op_desc: String,
        range_lbl: String,
        undo_checkpoint: u64,
        before_gen: u64,
    },
    Room {
        report: Option<PythonReport>,
        call: WireToolCall,
        label: String,
        result: JsonValue,
        transaction: u64,
        edit: RoomEdit,
        stop_after_receipt: bool,
    },
    PythonSandbox {
        call: WireToolCall,
        summary: String,
        expected_revision: (u64, u64, u64),
        job: PendingSandboxJob,
    },
}

enum TurnAction {
    Finish { visible: String, reasoning: Option<String>, calls: Result<Vec<WireToolCall>, String> },
    Confirm,
    Retry,
}

pub(super) struct ActiveTurn {
    prompt: String,
    cfg: AiConfig,
    messages: Vec<JsonValue>,
    turn_start_idx: usize,
    folded_rounds: usize,
    folded_tool_counts: std::collections::BTreeMap<String, usize>,
    overflow_compactions: usize,
    guard: TurnGuard,
    execution: execution::Execution,
    plan: Option<schedule::Plan>,
    local_recovery: bool,
    pending_calls: VecDeque<WireToolCall>,
    calculation: Option<PendingCalculation>,
    /// Warm persistent `MontyRepl` worker subprocess reused across `run_python`
    /// calls in this turn; automatically killed when `ActiveTurn` drops.
    sandbox_session: Option<crate::ai_sandbox::SandboxSession>,
    python_snapshot: Option<PythonSnapshot>,
    python_tabs: Option<Vec<(u64, String)>>,
    python_reads: Vec<Footprint>,
    python_reset_pending: bool,
    view: AiView,
    footprint: Vec<Footprint>,
    reads: Vec<ReadObservation>,
    awaiting_write_results: bool,
    retry_check: std::cell::Cell<Option<((u64, u64, u64), bool)>>,
    // Workbook revision at which `footprint` was last verified.
    revision: (u64, u64),
    // Unified `(doc_uid, wb.coord_epoch())` gate captured for this turn.
    gate: crate::bg_gate::CoordGate,
    // On retry, replace just the streamed text from the failed completion.
    content_start: usize,
    reasoning_start: usize,
}

impl ActiveTurn {
    #[cfg(test)]
    pub(super) fn restrict_to_business_evaluation(&mut self) {
        self.execution.job_policy.evaluation_only = true;
    }

    pub(super) fn start_recalculation(&mut self) { self.execution.time.start_calc(); }
    pub(super) fn end_recalculation(&mut self) { self.execution.time.end_calc(); }

    pub(super) fn workbook_schedule(&self) -> bool {
        self.plan.as_ref().is_some_and(|p|p.mode()==schedule::Mode::Workbook)
    }

    pub(super) fn pause_state(&self) -> Option<(bool, bool)> {
        self.plan.as_ref().filter(|_| self.pending_calls.is_empty()).map(|p| (p.paused, p.pause_requested))
    }

    fn invalidate_reads(&mut self) {
        for read in self.reads.drain(..) {
            self.execution.check_changed(&read);
        }
        self.footprint.clear();
    }

    fn refresh_session(&mut self) -> bool {
        let warm = self.sandbox_session.as_mut()
            .is_some_and(|s| s.ready_for_retry());
        if !warm {
            self.sandbox_session = None;
        }
        warm
    }

    fn completion_messages(&self, warm: bool) -> Vec<JsonValue> {
        let mut messages = self.messages.clone();
        if let Some(system) = messages.first_mut().filter(|m| m["role"] == "system") {
            if let Some(updated) = &self.execution.refreshed_system {
                system["content"] = json!(updated);
            }
            if let Some(state) = self.execution.business_plan.context()
                && let Some(text) = system["content"].as_str()
            {
                let delivery = if state["complete"] == true && state["report_verified"] == true {
                    "\n本次报告已由程序重开并逐格核验。请直接依据回执概括结果、差异和待复核项，不再读取 /output、调用 verify_files 或重复导出该报告。若用户另有独立要求，仅补做未完成部分。"
                } else {
                    ""
                };
                system["content"] = json!(format!("{text}\n业务任务清单与进度（程序记录）{state}{delivery}"));
            }
            if let Some(state) = self.execution.context(warm)
                && let Some(text) = system["content"].as_str()
            {
                // Only typed counters, validated IDs and machine statuses enter the system message.
                system["content"] = json!(format!("{text}\n本次任务进度（程序记录）{state}"));
            }
        }
        messages
    }

    pub(super) fn is_sandbox_running(&self) -> bool {
        matches!(self.calculation, Some(PendingCalculation::PythonSandbox { .. } | PendingCalculation::Room { .. }))
    }

    #[cfg(test)]
    pub(super) fn prompt_text(&self) -> &str {
        &self.prompt
    }

    #[cfg(test)]
    pub(super) fn push_pending_call_for_test(&mut self, call: WireToolCall) {
        self.pending_calls.push_back(call);
    }
}

fn bounded(mut text: String, bytes: usize) -> String {
    if text.len() > bytes {
        let mut end = bytes;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("…（已截短）");
    }
    text
}

fn eval_preview_is_self_contained(wb: &sheetcore::Workbook, si: usize, f: &str) -> bool {
    if f.is_empty() || !wb.names.is_empty() || f.contains('!') {
        return false;
    }
    let sh = wb.sheet(si);
    let other_tables = wb
        .sheets
        .iter()
        .enumerate()
        .any(|(j, s)| j != si && !s.tables.is_empty());
    let fb = f.as_bytes();
    let icase = |n: &[u8]| {
        fb.len() >= n.len() && fb.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n))
    };
    (!other_tables || !f.contains('['))
        && !icase(b"getpivotdata")
        && !icase(b"indirect")
        && !icase(b"rand")
        && !icase(b"today")
        && !icase(b"now")
        && !icase(b"cell")
        && !icase(b"info")
        && sh.tables.is_empty()
        && sh.hidden_rows.is_empty()
        && sh.hidden_rows_user.is_empty()
}

fn read_hash(result: &JsonValue) -> u64 {
    let mut hash = DefaultHasher::new();
    if let Some(hits) = result["hits"].as_array() {
        // The sparse store may reorder unchanged search hits when another page is inserted.
        let mut hits: Vec<_> = hits.iter().collect();
        hits.sort_unstable_by_key(|hit| (hit["sheet"].as_str(), hit["cell"].as_str()));
        hits.hash(&mut hash);
        result["has_more"].hash(&mut hash);
    } else {
        result.hash(&mut hash);
    }
    hash.finish()
}

#[inline]
fn hash_single_cell(
    wb: &sheetcore::Workbook,
    sheet: &sheetcore::model::Sheet,
    r: u32,
    c: u32,
    cell: &Cell,
    values: bool,
    calculated: bool,
    needs_calculation: &mut bool,
) -> u64 {
    let mut h = DefaultHasher::new();
    (r, c).hash(&mut h);
    cell.formula.hash(&mut h);
    if values {
        if !calculated && !*needs_calculation {
            *needs_calculation = cell.formula.is_some()
                || sheet.spilled.contains(&sheetcore::model::CellRef::new(r, c));
        }
        wb.styles.get(sheet.style_of(r, c)).format.hash(&mut h);
    }
    if values || cell.formula.is_none() {
        match &cell.value {
            Value::Number(n) => (2u8, n.to_bits()).hash(&mut h),
            Value::Text(t) => (3u8, t).hash(&mut h),
            Value::Bool(b) => (4u8, b).hash(&mut h),
            Value::Error(e) => (5u8, e.text()).hash(&mut h),
            Value::Empty => 6u8.hash(&mut h),
        }
    }
    h.finish()
}

/// Fingerprint what the script actually saw, before any later staged writes.
pub(crate) fn python_range_hash(wb: &sheetcore::Workbook, si: usize, rect: Rect) -> u64 {
    target_hash(wb, si, &FootprintTarget::Rect(rect), true, true)
        .expect("calculated value hash is always available")
}

/// Hash stored cells without expanding sparse selections such as entire columns.
fn target_hash(
    wb: &sheetcore::Workbook,
    si: usize,
    target: &FootprintTarget,
    values: bool,
    calculated: bool,
) -> Option<u64> {
    let sheet = wb.sheet(si);
    let mut needs_calculation = false;
    // Calls on the wire use sheet names. An old name must not silently resolve to
    // a different sheet while a confirmation card is open.
    let mut identity = DefaultHasher::new();
    sheet.name.hash(&mut identity);
    if values {
        wb.date_system.is_1904().hash(&mut identity);
    }
    let mut sum = identity.finish();
    match target {
        FootprintTarget::Rect(rect) => {
            let (mut r1, mut c1, mut r2, mut c2) = *rect;
            let mut area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
            if area > 4096 {
                // Large targets such as whole columns: only the used part can hold content.
                let Some((ur1, uc1, ur2, uc2)) = sheet.used_bounds() else {
                    return Some(sum);
                };
                (r1, c1, r2, c2) = (r1.max(ur1), c1.max(uc1), r2.min(ur2), c2.min(uc2));
                if r1 > r2 || c1 > c2 {
                    return Some(sum);
                }
                area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
            }
            if area <= sheet.len() as u64 {
                for r in r1..=r2 {
                    for c in c1..=c2 {
                        if let Some(cell) = sheet.get(r, c).filter(|cell| !cell.is_blank()) {
                            sum = sum.wrapping_add(hash_single_cell(
                                wb,
                                sheet,
                                r,
                                c,
                                cell.as_ref(),
                                values,
                                calculated,
                                &mut needs_calculation,
                            ));
                        }
                    }
                }
            } else {
                for (at, cell) in sheetcore::sync::iter_sheet_rect(sheet, (r1, c1, r2, c2)) {
                    sum = sum.wrapping_add(hash_single_cell(
                        wb,
                        sheet,
                        at.row,
                        at.col,
                        cell.as_ref(),
                        values,
                        calculated,
                        &mut needs_calculation,
                    ));
                }
            }
        }
        FootprintTarget::Cells(coords) => {
            for &(r, c) in coords {
                if let Some(cell) = sheet.get(r, c).filter(|cell| !cell.is_blank()) {
                    sum = sum.wrapping_add(hash_single_cell(
                        wb,
                        sheet,
                        r,
                        c,
                        cell.as_ref(),
                        values,
                        calculated,
                        &mut needs_calculation,
                    ));
                }
            }
        }
    }
    (calculated || !needs_calculation).then_some(sum)
}

impl AiState {
    pub(super) fn update_retry_tool_protocol(&mut self, cfg: &AiConfig) {
        if self.busy {
            return;
        }
        if let Some(turn) = &mut self.active_round {
            let mut updated = turn.cfg.clone();
            updated.native_tools = cfg.native_tools;
            updated.allow_unframed_text = cfg.allow_unframed_text;
            updated.execution_mode = cfg.execution_mode;
            if updated == *cfg {
                turn.cfg = updated;
            }
        }
    }

    fn remember(&mut self, prompt: String, answer: String) {
        self.wire_history.push_back((
            bounded(prompt, HISTORY_BYTES / 4),
            bounded(answer, HISTORY_BYTES / 4),
        ));
        let mut bytes = self
            .wire_history
            .iter()
            .map(|(p, a)| p.len() + a.len())
            .sum::<usize>();
        while self.wire_history.len() > HISTORY_TURNS || bytes > HISTORY_BYTES {
            let Some((prompt, answer)) = self.wire_history.pop_front() else {
                break;
            };
            bytes -= prompt.len() + answer.len();
        }
    }
}

fn default_unsaved_ai_export_dir() -> Option<std::path::PathBuf> {
    #[cfg(test)]
    {
        // Keep unit & integration tests strictly isolated under TestEnv's LOCALAPPDATA / TEMP.
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| Some(std::env::temp_dir()))
            .map(|base| base.join("CELLAN_导出"))
    }
    #[cfg(not(test))]
    {
        let docs = std::env::var_os("USERPROFILE")
            .filter(|v| !v.is_empty())
            .map(|u| std::path::PathBuf::from(u).join("Documents"));
        if let Some(d) = docs.filter(|d| d.is_dir()) {
            return Some(d.join("CELLAN_导出"));
        }
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(|base| std::path::PathBuf::from(base).join("CELLAN_导出"))
            .or_else(|| Some(std::env::temp_dir().join("CELLAN_导出")))
    }
}

impl SheetApp {
    pub(crate) fn python_target_sheet(&self) -> Option<usize> {
        match self.ai.active_round.as_ref() {
            Some(turn) => self.ai_sheet_by_identity(turn.view.sheet),
            None => self.wb.sheets.get(self.sheet_idx).map(|_| self.sheet_idx),
        }
    }

    pub(super) fn take_python_snapshot(&mut self) -> Box<sheetcore::Workbook> {
        let cached = self.ai.active_round.as_mut().and_then(|t| t.python_snapshot.take());
        let calculated = self.ai_calculated_workbook();
        let wb = calculated.unwrap_or(&self.wb);
        if let Some(cached) = cached
            && cached.matches(self.ai_calc_revision(), calculated.is_some(), wb, &self.wb)
        {
            return cached.wb;
        }
        Box::new(crate::ai_sandbox::host_ops::WorkbookBridge::capture_workbook(wb, &self.wb))
    }

    pub(super) fn cache_python_snapshot(&mut self, snapshot: Option<Box<sheetcore::Workbook>>) {
        let Some(wb) = snapshot else { return };
        let cached = PythonSnapshot {
            revision: self.ai_calc_revision(),
            calculated: self.ai_calculated_workbook().is_some(),
            wb,
        };
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.python_snapshot = Some(cached);
        }
    }

    /// Effective create-only export directory for AI `run_python` scripts.
    ///
    /// Returns `(dir_path, is_custom_override)`:
    /// 1. Explicit per-session override (`self.ai.sandbox_output_dir`).
    /// 2. Sibling `CELLAN_导出` folder next to the currently opened workbook (`self.wb.path`).
    /// 3. Fallback for unsaved workbooks (`Documents\CELLAN_导出`, or `TestEnv` isolated dir in tests).
    ///
    /// The directory is always opened lazily (`OutputDirSpec::new_lazy`), so no empty folder is
    /// created until a script actually writes an exported file.
    pub(crate) fn effective_ai_output_dir(&self) -> Option<(std::path::PathBuf, bool)> {
        if let Some(custom) = &self.ai.sandbox_output_dir {
            return Some((custom.clone(), true));
        }
        if let Some(wb_path) = &self.wb.path
            && let Some(parent) = wb_path.parent()
            && !parent.as_os_str().is_empty()
        {
            return Some((parent.join("CELLAN_导出"), false));
        }
        default_unsaved_ai_export_dir().map(|p| (p, false))
    }

    /// Recalculation requested by an AI write completes that write's baseline. Other
    /// recalculations must be compared with the values previously shown to the model.
    pub(crate) fn ai_recalculated(&mut self, previous_gen: u64) {
        let rev = self.ai_calc_revision();
        if let Some(turn)=self.ai.active_round.as_mut()
            && let Some(plan)=turn.plan.as_mut()
            && !plan.running && plan.rev==(rev.0, previous_gen, rev.2)
            && turn.gate.matches_workbook(self.doc_uid,&self.wb) {
            self.ai.schedule_board.advance_saved_revision(plan.rev,rev);
            plan.rev=rev;
        }
        if self.ai.bound_doc_uid == Some(self.doc_uid)
            && let Some(turn) = &self.ai.active_round
            && turn.awaiting_write_results
            && turn.revision == (previous_gen, self.workspace.wb_epoch)
            && turn.gate.matches_workbook(self.doc_uid, &self.wb)
        {
            self.refresh_ai_baseline();
        }
    }

    fn ai_view_now(&self) -> AiView {
        AiView {
            sheet: self.wb.sheet(self.sheet_idx).identity,
            rect: self.sel_rect(),
        }
    }

    fn ai_sheet_by_identity(&self, identity: u64) -> Option<usize> {
        self.wb.sheets.iter().position(|s| s.identity == identity)
    }

    fn ai_sheet_revs_now(&self) -> Vec<(u64, String, u64)> {
        self.wb
            .sheets
            .iter()
            .map(|s| (s.identity, s.name.clone(), s.coordinate_revision()))
            .collect()
    }

    fn ai_is_pure_tab_reorder(&self, before: &[(u64, String, u64)]) -> bool {
        self.wb.sheets.len() == before.len()
            && self.wb.sheets.iter().all(|s| {
                before.iter().any(|(id, name, rev)| {
                    *id == s.identity && name == &s.name && *rev == s.coordinate_revision()
                })
            })
    }

    /// A pure tab reorder (`move_sheet`) while a first read or write-result readback
    /// calculation is running does not shift cell coordinates or invalidate any prior read.
    fn ai_adopt_pure_tab_reorder_if_allowed(&mut self, sheet_revs: &[(u64, String, u64)]) {
        let allow = self.ai.active_round.as_ref().is_some_and(|turn| {
            turn.gate.doc_uid == self.doc_uid
                && turn.revision.1 == self.workspace.wb_epoch
                && !turn.gate.matches_workbook(self.doc_uid, &self.wb)
                && turn.reads.is_empty()
                && (turn.footprint.is_empty() || turn.awaiting_write_results)
        }) && self.ai_is_pure_tab_reorder(sheet_revs);
        if allow {
            let gate = crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb);
            if let Some(turn) = self.ai.active_round.as_mut() {
                turn.gate = gate;
            }
        }
    }

    pub(crate) fn start_ai_prompt(&mut self, user_text: String) {
        self.start_ai_prompt_with_wire(user_text, None);
    }

    pub(crate) fn start_ai_prompt_with_wire(
        &mut self,
        display_text: String,
        wire_override: Option<String>,
    ) {
        let display_prompt = display_text.trim().to_owned();
        if display_prompt.is_empty() || self.ai.busy {
            return;
        }
        let raw_wire = wire_override
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&display_prompt)
            .to_owned();
        self.ai.confirm_new_chat = false;
        self.ai.pending_turbo_confirm = None;
        if !self.finish_pending_edit() {
            self.ai.status_hint = self.status.clone();
            if self.ai.draft.trim().is_empty() {
                self.ai.draft = display_prompt;
            }
            return;
        }
        let previous = self.ai.business_rules.as_ref().filter(|_| self.ai.bound_doc_uid == Some(self.doc_uid));
        let (raw_wire, template) = match business::plan::template_action(&raw_wire, previous) {
            Some(business::plan::TemplateAction::Reply(answer)) => {
                self.append_ai_exchange(display_prompt, answer);
                self.ai.last_quick_action_wire = None;
                self.ai.status_hint = "本机业务模板".into();
                return;
            }
            Some(business::plan::TemplateAction::Use { prompt, rules }) => (prompt, Some(rules)),
            None => (raw_wire, None),
        };
        if !self.ai.cfg.has_api_key() && let Err(err) = self.ai.cfg.endpoint() {
            self.ai.settings_error = Some(err.clone());
            self.ai.status_hint = err;
            self.ai.settings_open = true;
            self.ai.draft_cfg = self.ai.cfg.clone();
            self.ai.draft_mode_explicitly_set = false;
            if self.ai.draft.trim().is_empty() {
                self.ai.draft = display_prompt;
            }
            return;
        }
        self.ai.sync_sandbox_mounts_for_doc(self.doc_uid);
        if self.ai.bound_doc_uid != Some(self.doc_uid) {
            self.ai.wire_history.clear();
            self.ai.business_rules = None;
        }
        self.ai.bound_doc_uid = Some(self.doc_uid);
        self.ai.calc_base = None;
        let ingested =
            pasted_paths::ingest_pasted_paths_in_prompt(&mut self.ai, self.doc_uid, &raw_wire);
        let wire_prompt = ingested.wire_prompt;
        self.ai.last_quick_action_wire = wire_override
            .filter(|w| !w.trim().is_empty())
            .map(|_| (display_prompt.clone(), wire_prompt.clone()));
        self.init_ai_turn(display_prompt, wire_prompt, template.as_ref());
        self.launch_ai_round();
    }

    fn init_ai_turn(&mut self, display_prompt: String, wire_prompt: String, template: Option<&business::plan::Rules>) {
        self.ai.schedule_board.progress = None;
        if business::plan::Plan::forget_requested(&wire_prompt) { self.ai.business_rules = None; }
        let mut execution = execution::Execution::default();
        execution.business_plan = business::plan::Plan::with_rules(&wire_prompt, template.or(self.ai.business_rules.as_ref()));
        execution.attachment_job = execution.business_plan.attachment_job(&wire_prompt, self.ai.sandbox_mounts.len());
        let messages = self.ai_plan_messages(&wire_prompt, &execution.business_plan, execution.attachment_job, template.is_some());
        execution.job_policy.requirements = execution.business_plan.requirements();
        let turn_start_idx = messages.len();
        self.ai.active_round = Some(ActiveTurn {
            prompt: wire_prompt,
            cfg: self.ai.cfg.clone(),
            messages,
            turn_start_idx,
            folded_rounds: 0,
            folded_tool_counts: std::collections::BTreeMap::new(),
            overflow_compactions: 0,
            guard: TurnGuard::default(),
            execution,
            plan: None,
            local_recovery: false,
            pending_calls: VecDeque::new(),
            calculation: None,
            sandbox_session: None,
            python_snapshot: None,
            python_tabs: None,
            python_reads: Vec::new(),
            python_reset_pending: false,
            view: self.ai_view_now(),
            footprint: Vec::new(),
            reads: Vec::new(),
            awaiting_write_results: false,
            retry_check: Default::default(),
            revision: (self.doc_gen, self.workspace.wb_epoch),
            gate: crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb),
            content_start: 0,
            reasoning_start: 0,
        });
        self.append_ai_exchange(display_prompt, String::new());
        self.ai.round = 1;
        self.ai.status_hint = format!("{} 正在分析请求…", self.ai.cfg.display_name);
    }

    fn append_ai_exchange(&mut self, display_prompt: String, answer: String) {
        let discard = (self.ai.messages.len() + 2).saturating_sub(2 * DISPLAY_TURNS);
        if discard > 0 {
            self.ai.pending_python_exports.retain_mut(|job| {
                let Some(index) = job.index.checked_sub(discard) else { return false };
                job.index = index;
                true
            });
            self.ai.messages.drain(..discard);
            self.ai.card_heights.clear();
        }
        for (role, content) in [
            (AiRole::User, display_prompt),
            (AiRole::Assistant, answer),
        ] {
            self.ai.messages.push(AiMessage {
                role,
                content,
                reasoning: String::new(),
                reasoning_open: false,
                tool_logs: Vec::new(),
                error: None,
                undo_ids: Vec::new(),
                exported_files: Vec::new(),
            });
        }
        self.ai.scroll_bottom = true;
        self.ai.stick_bottom_active = true;
    }

    #[cfg(test)]
    fn ai_prompt_messages(&self, prompt: &str) -> Vec<JsonValue> {
        let plan = business::plan::Plan::with_rules(prompt, self.ai.business_rules.as_ref());
        self.ai_plan_messages(prompt, &plan, plan.attachment_job(prompt, self.ai.sandbox_mounts.len()), false)
    }

    fn ai_plan_messages(&self, prompt: &str, plan: &business::plan::Plan, job: Option<business::plan::Job>, from_template: bool) -> Vec<JsonValue> {
        let (r1, c1, r2, c2) = self.sel_rect();
        let mut system = if let Some(job) = job {
            let roots = crate::ai_sandbox::mount_specs_from_paths(&self.ai.sandbox_mounts)
                .into_iter().map(|m|m.virtual_path).collect::<Vec<_>>();
            job.system(&roots)
        } else {
            format!(
            "{}\n当前活动工作表序号 {}/{}，选区 {}。\n{}",
            system_prompt(),
            self.sheet_idx + 1,
            self.wb.sheets.len(),
            range_label((r1, c1), (r2, c2)),
            self.ai.sandbox_context_prompt(),
            )
        };
        if job.is_some() {
            system.push_str(&plan.attachment_guidance());
        } else if let Some(steps) = plan.prior_guidance().or_else(|| native_plan::guidance(prompt)) {
            system.push('\n');
            system.push_str(&steps);
        }
        let mut messages = vec![json!({"role":"system","content":system})];
        // A named template is an independent task, even in a conversation
        // about different files. Only the validated rule is carried over.
        if !from_template {
            for (question, answer) in &self.ai.wire_history {
                messages.push(json!({"role":"user","content":question}));
                messages.push(json!({"role":"assistant","content":answer}));
            }
        }
        messages.push(json!({"role":"user","content":prompt}));
        messages
    }

    fn refresh_ai_mount_context(&mut self) {
        let Some(turn) = self.ai.active_round.as_mut() else { return };
        if !turn.execution.set_mounts(&self.ai.sandbox_mounts) {
            return;
        }
        turn.sandbox_session = None;
        let view = turn.view;
        let selection = range_label((view.rect.0, view.rect.1), (view.rect.2, view.rect.3));
        let si = self.wb.sheets.iter().position(|sh| sh.identity == view.sheet).unwrap_or(self.sheet_idx);
        let mut context = self.ai.sandbox_context_prompt();
        if let Some(turn) = self.ai.active_round.as_mut() {
            if let Some(steps) = turn.execution.business_plan.prior_guidance().or_else(|| native_plan::guidance(&turn.prompt)) {
                context.push('\n');
                context.push_str(&steps);
            }
            turn.execution.attachment_job = None;
            turn.execution.refreshed_system = Some(format!(
                "{}\n当前活动工作表序号 {}/{}，选区 {}。\n{context}\n附件已变化，请重新核对来源和已完成范围。",
                system_prompt(), si + 1, self.wb.sheets.len(), selection
            ));
        }
    }

    fn launch_ai_round(&mut self) {
        let revision = (self.doc_gen, self.workspace.wb_epoch);
        let gate = crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb);
        self.refresh_ai_mount_context();
        let Some(turn) = self.ai.active_round.as_mut() else {
            return;
        };
        let Some(last) = self.ai.messages.last_mut() else {
            return;
        };
        // Proactively keep long multi-step turns within a healthy context budget
        // without altering short turns or breaking tool_call/tool pairing.
        compact_turn_messages(
            &mut turn.messages,
            &mut turn.turn_start_idx,
            &mut turn.folded_rounds,
            &mut turn.folded_tool_counts,
            TURN_CONTEXT_BUDGET_BYTES,
            KEEP_RECENT_TOOL_ROUNDS,
            &last.tool_logs,
            false,
        );
        turn.content_start = last.content.len();
        turn.reasoning_start = last.reasoning.len();
        turn.revision = revision;
        turn.gate = gate;
        let cancel = Arc::new(RequestCancel::default());
        let warm = turn.refresh_session();
        let messages = turn.completion_messages(warm);
        turn.execution.time.start_model();
        let rx = spawn_completion_round(
            turn.cfg.clone(),
            turn.execution.attachment_job,
            messages,
            cancel.clone(),
            self.ai.ui_ctx.clone(),
        );
        self.ai.busy = true;
        self.ai.cancel = Some(cancel);
        self.ai.rx = Some(rx);
    }

    fn handle_ai_context_overflow(&mut self, error: String) {
        let can_compact = self
            .ai
            .active_round
            .as_ref()
            .is_some_and(|t| t.overflow_compactions < MAX_OVERFLOW_COMPACTIONS);
        if !can_compact {
            self.fail_ai_round(error, true);
            return;
        }
        let shrank = {
            let Some(turn) = self.ai.active_round.as_mut() else {
                return;
            };
            let tool_logs = self
                .ai
                .messages
                .last()
                .map(|m| m.tool_logs.as_slice())
                .unwrap_or(&[]);
            turn.overflow_compactions += 1;
            let cur_bytes = messages_byte_len(&turn.messages);
            let target_budget = (cur_bytes / 2).max(12 * 1024);
            let keep_recent = match turn.overflow_compactions {
                1 => 4,
                2 => 2,
                _ => 1,
            };
            compact_turn_messages(
                &mut turn.messages,
                &mut turn.turn_start_idx,
                &mut turn.folded_rounds,
                &mut turn.folded_tool_counts,
                target_budget,
                keep_recent,
                tool_logs,
                true,
            )
        };
        if !shrank {
            self.fail_ai_round(error, true);
            return;
        }
        if let Some(turn) = self.ai.active_round.as_ref()
            && let Some(last) = self.ai.messages.last_mut()
        {
            last.error = None;
            last.content.truncate(turn.content_start);
            last.reasoning.truncate(turn.reasoning_start);
        }
        self.ai.status_hint = "上下文接近模型上限，正在自动压缩较早步骤并继续…".into();
        self.launch_ai_round();
    }

    pub(super) fn can_retry_ai_round(&self) -> bool {
        !self.ai.busy
            && self.ai.bound_doc_uid == Some(self.doc_uid)
            && self.ai.active_round.as_ref().is_some_and(|turn| {
                if turn.cfg != self.ai.cfg {
                    return false;
                }
                let revision = (self.doc_gen, self.workspace.wb_epoch, self.wb.coord_epoch());
                if let Some((checked, valid)) = turn.retry_check.get()
                    && checked == revision
                {
                    return valid;
                }
                // A stale manual calculation is checked in the background when retry is clicked.
                let valid = self.ai_validation_needs_calculation(turn) || self.ai_turn_conflict(turn).is_none();
                turn.retry_check.set(Some((revision, valid)));
                valid
            })
    }

    pub(super) fn can_retry_ai_round_ui(&self) -> bool {
        !self.ai.busy
            && self.ai.bound_doc_uid == Some(self.doc_uid)
            && self.ai.active_round.as_ref().is_some_and(|turn| {
                if turn.cfg != self.ai.cfg
                    || turn.revision.1 != self.workspace.wb_epoch
                    || !turn.gate.matches_workbook(self.doc_uid, &self.wb)
                {
                    return false;
                }
                if self.ai_sheet_by_identity(turn.view.sheet).is_none() {
                    return false;
                }
                let revision = (self.doc_gen, self.workspace.wb_epoch, self.wb.coord_epoch());
                if turn.revision == (revision.0, revision.1) {
                    return true;
                }
                if let Some((checked, valid)) = turn.retry_check.get()
                    && checked == revision
                {
                    return valid;
                }
                let has_heavy_preview = turn.reads.iter().any(|r| matches!(r.call.name.as_str(), "eval_preview" | "verify_workbook_result"))
                    && self.wb.sheets.iter().map(|s| s.len()).sum::<usize>() > 10_000;
                if has_heavy_preview {
                    return true;
                }
                self.can_retry_ai_round()
            })
    }

    pub(super) fn retry_failed_ai_round(&mut self) {
        if !self.can_retry_ai_round() {
            return;
        }
        let ctx = self.ai.ui_ctx.clone().unwrap_or_default();
        self.validate_ai_action(TurnAction::Retry, &ctx);
    }

    fn resume_failed_ai_round(&mut self) {
        let Some(turn) = &mut self.ai.active_round else {
            return;
        };
        if let Some(last) = self.ai.messages.last_mut() {
            last.error = None;
            last.content.truncate(turn.content_start);
            last.reasoning.truncate(turn.reasoning_start);
        }
        self.ai.scroll_bottom = true;
        self.ai.stick_bottom_active = true;
        self.launch_ai_round();
        if let Some(turn) = &self.ai.active_round {
            let session_note = match turn.execution.session(turn.sandbox_session.is_some()) {
                "warm" => "Python 会话已保留",
                "reset" => "Python 会话已重置，需重新初始化变量",
                _ => "尚未启动 Python",
            };
            self.ai.status_hint = format!("正在重试第 {} 轮，{session_note}", self.ai.round);
        }
    }

    pub(crate) fn stop_ai_generation(&mut self) {
        if let Some(p) = self.ai.schedule_board.progress.as_mut() {
            p.stage = "已停止".into();
        }
        if self.ai.bound_doc_uid == Some(self.doc_uid)
            && let Some(PendingCalculation::Room { stop_after_receipt, .. }) =
                self.ai.active_round.as_mut().and_then(|turn| turn.calculation.as_mut())
        {
            *stop_after_receipt = true;
            self.ai.status_hint = "已停止后续生成，正在核对已提交的协作操作".into();
            return;
        }
        if self.ai.bound_doc_uid == Some(self.doc_uid)
            && let Some(PendingCalculation::Structure { stop_after_receipt, .. }) =
                self.ai.active_round.as_mut().and_then(|turn| turn.calculation.as_mut())
        {
            // The request has already left this client. Keep its eventual undo ticket.
            *stop_after_receipt = true;
            self.ai.status_hint = "已停止后续生成，正在核对已提交的行列变更".into();
            return;
        }
        if let Some(PendingCalculation::PythonSandbox { job, .. }) = self
            .ai
            .active_round
            .as_ref()
            .and_then(|turn| turn.calculation.as_ref())
        {
            job.cancel.cancel();
            self.ai.record_live_python_exports();
        }
        self.ai.preview_revision = None;
        self.ai.diff_job = None;
        self.ai.pending_command_revision = None;
        self.ai.object_job = None;
        self.ai.pending_object = None;
        self.ai.structure_receipt = None;
        self.ai.pending_canvas_room_tx = None;
        if let Some(c) = self.ai.cancel.take() {
            c.cancel();
        }
        self.ai.busy = false;
        self.ai.rx = None;
        if let (Some(turn), Some(last)) = (&mut self.ai.active_round, self.ai.messages.last_mut()) {
            turn.execution.finish_log(last);
        }
        self.ai.active_round = None;
        self.ai.calc_base = None;
        self.ai.confirmation_label = None;
        self.ai.pending_python = None;
        self.ai.pending_preview = None;
        if let Some(last) = self.ai.messages.last_mut()
            && last.role == AiRole::Assistant
            && last.content.is_empty()
            && last.error.is_none()
        {
            last.content = "已停止生成。".into();
        }
        self.ai.status_hint = "已停止生成".into();
    }

    fn fail_ai_round(&mut self, error: String, retry: bool) {
        if let Some(p) = self.ai.schedule_board.progress.as_mut() {
            p.stage = "已中断".into();
            p.fail(error.clone());
        }
        if let Some(PendingCalculation::PythonSandbox { job, .. }) = self
            .ai
            .active_round
            .as_ref()
            .and_then(|turn| turn.calculation.as_ref())
        {
            job.cancel.cancel();
        }
        // A transport retry resumes the same tool history and the same committed
        // Python state. Validation still runs before retrying the model request.
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.execution.time.end_model();
            if !retry {
                turn.sandbox_session = None;
                if let Some(last) = self.ai.messages.last_mut() {
                    turn.execution.finish_log(last);
                }
            }
        }
        self.ai.preview_revision = None;
        self.ai.diff_job = None;
        self.ai.pending_command_revision = None;
        self.ai.object_job = None;
        self.ai.pending_object = None;
        self.ai.structure_receipt = None;
        self.ai.pending_canvas_room_tx = None;
        self.ai.rx = None;
        self.ai.cancel = None;
        self.ai.busy = false;
        self.ai.confirmation_label = None;
        self.ai.pending_python = None;
        self.ai.pending_preview = None;
        if !retry {
            self.ai.active_round = None;
            self.ai.calc_base = None;
        }
        self.ai.status_hint = split_ai_error(&error).0.to_owned();
        if let Some(last) = self.ai.messages.last_mut() {
            last.error = Some(error);
        }
    }

    pub(crate) fn poll_ai(&mut self, ctx: &egui::Context) {
        self.ai.ui_ctx = Some(ctx.clone());
        self.ai.schedule_board.poll(ctx);
        self.ai.record_live_python_exports();
        self.ai.sync_sandbox_mounts_for_doc(self.doc_uid);
        if self.ai.schedule_board.resume.is_some() && self.tasks.saving.is_none() {
            let rev = self.ai_calc_revision();
            if !self.wb.dirty {
                let saved = self.tasks.clean_save_generations;
                self.ai.schedule_board.observe_save(rev, saved, ctx);
                if let Some(plan) = self.ai.active_round.as_mut().and_then(|t| t.plan.as_mut())
                    && saved.is_some_and(|(start,end)| (plan.rev.1==start || plan.rev.1==end) && rev.1==end)
                    && plan.rev.0 == rev.0 && plan.rev.2 == rev.2 {
                    plan.rev = rev;
                    if !self.ai.schedule_board.saving() {
                        plan.sync_saved_prefix(&self.ai.schedule_board);
                    }
                }
            }
        }
        if !self.ai.busy {
            return;
        }
        if self.ai.bound_doc_uid != Some(self.doc_uid) {
            self.stop_ai_generation();
            self.fail_ai_round("活动工作簿已切换，本轮已终止。".into(), false);
            return;
        }
        if self.poll_ai_schedule(ctx) { return; }
        if let Some(job) = self.ai.object_job.take() {
            if job.revision != self.ai_calc_revision() {
                self.fail_ai_round("准备分析期间工作簿已变更，请重新生成预览".into(), false);
                return;
            }
            match job.rx.try_recv() {
                Ok(done) => {
                    match done.and_then(|plan| plan.preview(self).map(|preview| (plan, preview))) {
                        Ok((plan, (label, preview))) => {
                            let auto_apply = self
                                .ai
                                .active_round
                                .as_ref()
                                .and_then(|t| t.pending_calls.front())
                                .is_some_and(|call| {
                                    !self.ai_call_requires_confirmation_in_mode(
                                        &call.spec,
                                        self.ai.cfg.execution_mode,
                                    )
                                });
                            if auto_apply {
                                if let Some(call) = self
                                    .ai
                                    .active_round
                                    .as_mut()
                                    .and_then(|t| t.pending_calls.pop_front())
                                {
                                    let checkpoint = self.undo.checkpoint();
                                    let (applied_label, result) = plan.apply(self);
                                    if let Some(last) = self.ai.messages.last_mut() {
                                        last.undo_ids.extend(self.undo.ids_since(checkpoint));
                                    }
                                    self.record_ai_tool_result(&call, applied_label, result);
                                    self.continue_ai_tools(ctx, false);
                                }
                            } else {
                                self.ai.pending_object = Some(plan);
                                self.ai.pending_command_revision = Some(job.revision);
                                self.ai.preview_revision = Some(job.revision);
                                self.ai.pending_preview = Some(Arc::new(preview));
                                self.ai.confirmation_label = Some(label);
                                self.ai.status_hint = "正在等待你确认分析操作".into();
                            }
                        }
                        Err(error) => {
                            if let Some(call) = self
                                .ai
                                .active_round
                                .as_mut()
                                .and_then(|t| t.pending_calls.pop_front())
                            {
                                self.record_ai_observation(
                                    call.id,
                                    error.clone(),
                                    json!({"ok":false,"error":error}),
                                );
                                self.continue_ai_tools(ctx, false);
                            }
                        }
                    }
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => self.ai.object_job = Some(job),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.fail_ai_round("分析预览任务中断".into(), false)
                }
            }
            return;
        }
        if let Some(diff) = self.ai.diff_job.take() {
            if diff.revision != self.ai_calc_revision() {
                self.fail_ai_round("生成预览期间工作簿已修改，请重新生成预览".into(), false);
                return;
            }
            match diff.rx.try_recv() {
                Ok(Ok(preview)) => {
                    let auto_apply = self
                        .ai
                        .active_round
                        .as_ref()
                        .and_then(|t| t.pending_calls.front())
                        .is_some_and(|call| {
                            !self.ai_call_requires_confirmation_in_mode(
                                &call.spec,
                                self.ai.cfg.execution_mode,
                            )
                        });
                    self.ai.pending_preview = Some(Arc::new(preview));
                    if auto_apply {
                        self.validate_ai_action(TurnAction::Confirm, ctx);
                    } else {
                        self.ai.confirmation_label = Some(diff.label);
                        self.ai.status_hint = "正在等待你确认表格操作".into();
                    }
                }
                Ok(Err(e)) => self.fail_ai_round(e, false),
                Err(std::sync::mpsc::TryRecvError::Empty) => self.ai.diff_job = Some(diff),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.fail_ai_round("生成预览失败".into(), false)
                }
            }
            return;
        }
        let calculation = self.ai.active_round.as_mut().and_then(|t| t.calculation.take());
        if let Some(mut calculation) = calculation {
            if matches!(calculation, PendingCalculation::ScheduleIo) {
                if self.ai.schedule_board.saving() {
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        turn.calculation = Some(PendingCalculation::ScheduleIo);
                    }
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                } else if let Some(err) = self.ai.schedule_board.take_write_error() {
                    self.fail_ai_round(format!("保存任务进度失败：{err}"), false);
                } else {
                    self.continue_ai_tools(ctx, false);
                }
                return;
            }
            if matches!(calculation, PendingCalculation::ScheduleRecover) {
                if self.ai.schedule_board.loading() {
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        turn.calculation = Some(PendingCalculation::ScheduleRecover);
                    }
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                } else {
                    self.ai.active_round = None;
                    self.ai.busy = false;
                    self.finish_ai_schedule_recover(ctx);
                }
                return;
            }
            if let PendingCalculation::ScheduleLoad { call } = calculation {
                if self.ai.schedule_board.loading() {
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        turn.calculation = Some(PendingCalculation::ScheduleLoad { call });
                    }
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                } else {
                    self.continue_ai_tools_checked(ctx, false, Some(call));
                }
                return;
            }
            if let PendingCalculation::FillFormulaPrep { call, sheet, job } = calculation {
                if self.ai_calc_revision() != job.expected_revision
                    || self.ai_sheet_by_identity(job.sheet_id).is_none()
                {
                    self.fail_ai_round(
                        "填充公式期间工作簿已变更，已取消写入以保护数据。".into(),
                        false,
                    );
                    return;
                }
                match job.rx.try_recv() {
                    Err(TryRecvError::Empty) => {
                        self.ai.status_hint = "正在后台准备批量公式…".into();
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.calculation = Some(PendingCalculation::FillFormulaPrep {
                                call,
                                sheet,
                                job,
                            });
                        }
                        ctx.request_repaint_after(std::time::Duration::from_millis(16));
                        return;
                    }
                    Err(TryRecvError::Disconnected) | Ok(None) => {
                        self.fail_ai_round("批量公式准备中断，当前工作簿未被修改。".into(), false);
                        return;
                    }
                    Ok(Some(prepared)) => {
                        let before_rev = self.ai_calc_revision();
                        let commit_start = std::time::Instant::now();
                        let checkpoint = self.undo.checkpoint();
                        let outcome = self.commit_prepared_fill_formula_range(prepared, true, true);
                        if outcome.is_ok()
                            && let Some(last) = self.ai.messages.last_mut()
                        {
                            last.undo_ids.extend(self.undo.ids_since(checkpoint));
                        }
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.execution.time.commit += commit_start.elapsed();
                        }
                        let (written, touched) = match outcome {
                            Ok(ok) => ok,
                            Err((label, result)) => {
                                self.record_ai_tool_result(&call, label, result);
                                self.continue_ai_tools(ctx, false);
                                return;
                            }
                        };
                        let recalc_start = std::time::Instant::now();
                        self.fast_recalc_cells(&touched);
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.execution.time.recalc += recalc_start.elapsed();
                        }
                        self.note_ai_written_cells(before_rev, written.sheet_id, &written.keys);
                        match self.with_calculated_ai_view(
                            ctx,
                            Box::new(move |view| written.result(view.wb)),
                        ) {
                            AiToolOutput::Ready(label, result) => {
                                self.record_ai_tool_result(&call, label, result);
                                self.continue_ai_tools(ctx, false);
                            }
                            AiToolOutput::Calculating(calc_job) => {
                                self.note_ai_footprint(&call.spec, &JsonValue::Null);
                                self.refresh_ai_baseline();
                                let sheet_revs = self.ai_sheet_revs_now();
                                if let Some(turn) = self.ai.active_round.as_mut() {
                                    turn.awaiting_write_results = true;
                                    turn.calculation = Some(PendingCalculation::Tool {
                                        call,
                                        job: calc_job,
                                        sheet,
                                        sheet_revs,
                                    });
                                }
                                self.ai.status_hint = "正在核对表格计算结果…".into();
                            }
                            AiToolOutput::Reordering { .. } => unreachable!(),
                        }
                        let _ = job.started;
                        return;
                    }
                }
            }
            if let PendingCalculation::StyleRangePrep { call, sheet, job } = calculation {
                if self.ai_calc_revision() != job.expected_revision
                    || self.ai_sheet_by_identity(job.sheet_id).is_none()
                    || self.net.is_some() != job.expected_has_net
                {
                    self.fail_ai_round(
                        "设置样式期间工作簿已变更，已取消写入以保护数据。".into(),
                        false,
                    );
                    return;
                }
                match job.rx.try_recv() {
                    Err(TryRecvError::Empty) => {
                        self.ai.status_hint = "正在后台准备批量样式…".into();
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.calculation = Some(PendingCalculation::StyleRangePrep {
                                call,
                                sheet,
                                job,
                            });
                        }
                        ctx.request_repaint_after(std::time::Duration::from_millis(16));
                        return;
                    }
                    Err(TryRecvError::Disconnected) | Ok(None) => {
                        self.fail_ai_round("批量样式准备中断，当前工作簿未被修改。".into(), false);
                        return;
                    }
                    Ok(Some(prepared)) => {
                        let before_gen = self.doc_gen;
                        let commit_start = std::time::Instant::now();
                        let checkpoint = self.undo.checkpoint();
                        let (label, result) = self.commit_prepared_style_range(prepared);
                        if self.doc_gen != before_gen {
                            self.ai.calc_base = None;
                            if let Some(last) = self.ai.messages.last_mut() {
                                last.undo_ids.extend(self.undo.ids_since(checkpoint));
                            }
                        }
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.execution.time.commit += commit_start.elapsed();
                        }
                        let _ = (sheet, job.started);
                        self.record_ai_tool_result(&call, label, result);
                        self.continue_ai_tools(ctx, false);
                        return;
                    }
                }
            }
            if let PendingCalculation::Preflight { call, job } = calculation {
                if job.revision != self.ai_calc_revision() || job.mounts != self.ai.sandbox_mounts {
                    self.fail_ai_round("预检期间工作簿或附件已变化，脚本未执行。".into(), false);
                    return;
                }
                let result = match job.rx.try_recv() {
                    Ok(result) => result,
                    Err(TryRecvError::Empty) => {
                        self.ai.active_round.as_mut().unwrap().calculation =
                            Some(PendingCalculation::Preflight { call, job });
                        ctx.request_repaint_after(std::time::Duration::from_millis(60));
                        return;
                    }
                    Err(TryRecvError::Disconnected) => Err("脚本预检中断".into()),
                };
                self.ai.active_round.as_mut().unwrap().execution.time.preflight += job.started.elapsed();
                if let Ok(shadowed) = result {
                    self.ai.active_round.as_mut().unwrap().execution.shadowed = shadowed;
                    self.continue_ai_tools_checked(ctx, false, Some(call));
                } else if let Err(error) = result {
                    let (mut label, mut result) = preflight_error(&error);
                    if self.ai.active_round.as_ref().is_some_and(|t| t.local_recovery) {
                        self.fail_ai_round(label, false);
                    } else {
                        self.ai.active_round.as_mut().unwrap().execution.note_batch(&call.spec, &mut label, &mut result, false);
                        self.record_ai_observation(call.id, label, result);
                        self.continue_ai_tools(ctx, false);
                    }
                }
                return;
            }
            if matches!(calculation, PendingCalculation::Room { .. }) {
                self.poll_ai_room(ctx, calculation);
                return;
            }
            if let PendingCalculation::Structure {
                call,
                label,
                mut result,
                mut receipt,
                stop_after_receipt,
            } = calculation
            {
                match receipt.poll(self) {
                    None => {
                        self.ai.active_round.as_mut().unwrap().calculation =
                            Some(PendingCalculation::Structure {
                                call,
                                label,
                                result,
                                receipt,
                                stop_after_receipt,
                            })
                    }
                    Some(Err(error)) => self.fail_ai_round(error, false),
                    Some(Ok(undo_id)) => {
                        self.ai.structure_receipt = None;
                        if let (Some(id), Some(message)) = (undo_id, self.ai.messages.last_mut()) {
                            message.undo_ids.push(id);
                        }
                        result["pending_structure"] = json!(false);
                        self.record_ai_tool_result(&call, label, result);
                        if stop_after_receipt {
                            self.stop_ai_generation();
                            self.ai.status_hint = "已核对行列变更并停止生成，可以撤销本轮操作".into();
                        } else {
                            self.continue_ai_tools(ctx, false);
                        }
                    }
                }
                return;
            }
            if let PendingCalculation::Reorder {
                call,
                sheet_id,
                gate,
                op_desc,
                range_lbl,
                undo_checkpoint,
                before_gen,
            } = calculation
            {
                if gate.is_stale(self.doc_uid, &self.wb)
                    || self.ai_sheet_by_identity(sheet_id).is_none()
                {
                    self.fail_ai_round(
                        "数据操作期间工作簿结构或目标工作表已变化，本轮已终止。".into(),
                        false,
                    );
                    return;
                }
                self.poll_reorder();
                if self.tasks.reorder.is_some() {
                    self.ai.status_hint = format!("正在执行{op_desc}…");
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        turn.calculation = Some(PendingCalculation::Reorder {
                            call,
                            sheet_id,
                            gate,
                            op_desc,
                            range_lbl,
                            undo_checkpoint,
                            before_gen,
                        });
                    }
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    return;
                }
                if let Some(last) = self.ai.messages.last_mut() {
                    last.undo_ids.extend(self.undo.ids_since(undo_checkpoint));
                }
                let changed = self.doc_gen != before_gen;
                if changed {
                    self.ai.calc_base = None;
                }
                let noop_ok = !changed
                    && (self.status.starts_with("已按") || self.status == "没有重复行");
                let (label, result) = if changed || noop_ok {
                    (
                        format!("{op_desc} {range_lbl}"),
                        json!({"ok": true, "status": self.status}),
                    )
                } else {
                    (
                        format!("{op_desc} {range_lbl} 未执行"),
                        json!({"ok": false, "status": self.status}),
                    )
                };
                let needs_calc = changed
                    && self.ai_calculated_workbook().is_none()
                    && self.ai.active_round.as_ref().is_some_and(|turn| {
                        turn.reads.iter().any(|r| r.call.name != "inspect_workbook")
                            || turn.footprint.iter().any(|f| f.values)
                    });
                if needs_calc {
                    let (c_label, c_result) = (label.clone(), result.clone());
                    if let AiToolOutput::Calculating(job) = self.with_calculated_ai_view(
                        ctx,
                        Box::new(move |_| (c_label.clone(), c_result.clone())),
                    ) {
                        self.note_ai_footprint(&call.spec, &JsonValue::Null);
                        self.refresh_ai_baseline();
                        let sheet_revs = self.ai_sheet_revs_now();
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.awaiting_write_results = true;
                            turn.calculation = Some(PendingCalculation::Tool {
                                call,
                                sheet: Some(sheet_id),
                                sheet_revs,
                                job,
                            });
                        }
                        self.ai.status_hint = "正在核对表格计算结果…".into();
                        return;
                    }
                }
                self.record_ai_tool_result(&call, label, result);
                self.continue_ai_tools(ctx, false);
                return;
            }
            if let PendingCalculation::PythonSandbox {
                call,
                summary,
                expected_revision,
                job,
            } = calculation
            {
                if self.ai_calc_revision() != expected_revision {
                    job.cancel.cancel();
                    self.fail_ai_round(
                        "Python 沙箱运行期间工作簿已变更，已取消提交以保护数据。".into(),
                        false,
                    );
                    return;
                }
                if let Ok(reply) = job.snapshot_requests.try_recv() {
                    let _ = reply.send(self.take_python_snapshot());
                }
                let outcome = job.rx.try_recv();
                if let Ok(done) = &outcome && let Some(turn) = self.ai.active_round.as_mut() {
                    turn.execution.time.sandbox(done.elapsed_ms, job.progress.host_elapsed_ms());
                    if let Some(plan) = turn.plan.as_mut() {
                        let peak = done.outcome.as_ref().ok().and_then(|(r,_)| r.stats.peak_process_memory_bytes).unwrap_or(0);
                        plan.telemetry(done.elapsed_ms,peak,done.image_bytes);
                    }
                }
                match outcome {
                    Err(TryRecvError::Empty) => {
                        let snap = job.progress.snapshot();
                        self.ai.status_hint = format_sandbox_progress(&snap);
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.calculation = Some(PendingCalculation::PythonSandbox {
                                call,
                                summary,
                                expected_revision,
                                job,
                            });
                        }
                        ctx.request_repaint_after(std::time::Duration::from_millis(120));
                        return;
                    }
                    Err(TryRecvError::Disconnected) => {
                        let err = "Python 沙箱工作线程意外中断，当前工作簿未被修改。";
                        self.record_ai_tool_result(
                            &call,
                            format!("Python 沙箱失败：{summary}"),
                            json!({"ok": false, "summary": summary, "error": err, "error_code":"worker_lost", "session_reset":true}),
                        );
                        self.continue_ai_tools(ctx, false);
                        return;
                    }
                    Ok(SandboxJobResult {
                        outcome: Err(crate::ai_sandbox::SandboxError::Cancelled),
                        ..
                    }) => {
                        self.stop_ai_generation();
                        return;
                    }
                    Ok(SandboxJobResult {
                        outcome: Err(err),
                        session,
                        report,
                        snapshot,
                        ..
                    }) => {
                        self.cache_python_snapshot(snapshot);
                        if matches!(err, crate::ai_sandbox::SandboxError::ScriptError { .. })
                            && let Some(sess) = session
                            && sess.is_alive()
                            && let Some(turn) = self.ai.active_round.as_mut()
                        {
                            turn.sandbox_session = Some(sess);
                        }
                        let msg = err.user_message();
                        let stdout = err.stdout().to_owned();
                        let short_err = concise_sandbox_error_snippet(&msg);
                        let log_label = if short_err.is_empty() {
                            format!("Python 沙箱执行失败：{summary}")
                        } else {
                            format!("Python 沙箱执行失败：{summary}（{short_err}）")
                        };
                        let mut payload = json!({
                            "ok": false,
                            "summary": summary,
                            "error": msg,
                            "error_code": execution::sandbox_error_code(&err),
                            "stdout": stdout,
                        });
                        if let Some(hint) = sandbox_error_steering_hint(&msg) {
                            payload["hint"] = json!(hint);
                        }
                        payload["session_restored"] = json!(self.ai.active_round.as_ref()
                            .is_some_and(|turn| turn.sandbox_session.is_some()));
                        payload["session_reset"] = json!(payload["session_restored"] != true);
                        let mut log_label = log_label;
                        report.annotate(&mut self.ai, &self.wb, &mut log_label, &mut payload);
                        self.record_ai_tool_result(&call, log_label, payload);
                        self.continue_ai_tools(ctx, false);
                        return;
                    }
                    Ok(SandboxJobResult {
                        outcome: Ok((sbx_res, mut patch)),
                        proofs,
                        mut session,
                        report,
                        snapshot,
                        ..
                    }) => {
                        self.cache_python_snapshot(snapshot);
                        if let Some(plan) = self.ai.active_round.as_mut().and_then(|t| t.plan.as_mut()) {
                            let invalid = match proofs {
                                Err(e) => Some(e),
                                Ok(_) if plan.mode()==schedule::Mode::Export && (!patch.is_empty() || patch.exported_files().is_empty()) =>
                                    Some("仅导出计划每批必须新建文件，禁止同时修改工作簿".to_owned()),
                                Ok(_) if patch.requested_sheet_switch() || patch.stats().sheets_created>0 || patch.stats().sheets_renamed>0 =>
                                    Some("连续任务不能切换、新建或重命名工作表".to_owned()),
                                Ok(proofs) => { plan.add_exports(proofs); None }
                            };
                            if let Some(reason) = invalid {
                                let mut label = format!("连续任务未提交：{reason}");
                                let mut result = json!({"ok":false,"error":reason,"error_code":"commit_rejected"});
                                report.annotate(&mut self.ai, &self.wb, &mut label, &mut result);
                                self.record_ai_tool_result(&call,label,result);
                                self.continue_ai_tools(ctx,false);
                                return;
                            }
                        }
                        let mismatch = report.files_mismatch() && call.spec.arguments.get("batch_id").is_some();
                        if mismatch && patch.exported_files().is_empty() {
                            // Never redirect an implicit-sheet retry to a view selected by a failed batch.
                            patch.discard_sheet_switch();
                        }
                        let (mut label, mut result) =
                            self.commit_ai_python_patch(&summary, sbx_res, patch, true);
                        if result["ok"] == true && mismatch
                            && result["mutated_workbook"] != true && result.get("pending_room_tx").is_none()
                            && !result["exported_files"].as_array().is_some_and(|files| !files.is_empty())
                        {
                            // A caught host error may produce an empty, syntactically successful
                            // batch. Restore its variables before retrying the same index.
                            result["ok"] = json!(false);
                            result["error_code"] = json!("file_mismatch");
                            result["error"] = json!("文件核对有差异且未写入或导出，请修正后重新执行本批");
                        }
                        if result["ok"] == false {
                            if let Some(sess) = session.as_mut() {
                                sess.reject_last_exec();
                            }
                            result["session_restored"] = json!(session.is_some());
                        }
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.sandbox_session = session;
                        }
                        if let Some(transaction) = result.get("pending_room_tx").and_then(JsonValue::as_u64) {
                            self.wait_ai_room(call, label, result, transaction, Some(report));
                            return;
                        }
                        report.annotate(&mut self.ai, &self.wb, &mut label, &mut result);
                        self.record_ai_tool_result(&call, label, result);
                        self.continue_ai_tools(ctx, false);
                        return;
                    }
                }
            }
            let job = match &mut calculation {
                PendingCalculation::Tool { call, sheet, job, .. } => {
                    if self.ai_read_sheet(&call.spec) != *sheet {
                        self.fail_ai_round("核对期间工具的目标工作表已变化，本轮已终止。".into(), false);
                        return;
                    }
                    job
                }
                PendingCalculation::WriteBatch { calls, job, .. } => {
                    if calls.iter().any(|(c, sh)| self.ai_read_sheet(&c.spec) != *sh) {
                        self.fail_ai_round("核对期间工具的目标工作表已变化，本轮已终止。".into(), false);
                        return;
                    }
                    job
                }
                PendingCalculation::Schedule { job }
                | PendingCalculation::Validate { job, .. }
                | PendingCalculation::PrepareObject { job } => job,
                PendingCalculation::Reorder { .. }
                | PendingCalculation::Structure { .. }
                | PendingCalculation::Preflight { .. }
                | PendingCalculation::ScheduleLoad { .. }
                | PendingCalculation::ScheduleRecover
                | PendingCalculation::ScheduleIo
                | PendingCalculation::FillFormulaPrep { .. }
                | PendingCalculation::StyleRangePrep { .. }
                | PendingCalculation::Room { .. }
                | PendingCalculation::PythonSandbox { .. } => unreachable!(),
            };
            match self.poll_ai_calculation(job, ctx) {
                CalcPoll::Pending(progress) => {
                    self.ai.status_hint = match progress {
                        Some((done, total)) => format!(
                            "正在核对表格计算结果… {}%",
                            done.min(total) * 100 / total.max(1)
                        ),
                        None => "正在核对表格计算结果…".into(),
                    };
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        turn.calculation = Some(calculation);
                    }
                }
                CalcPoll::Failed(error) => self.fail_ai_round(format!("{error}，本轮已终止。"), false),
                CalcPoll::Ready(label, result) => match calculation {
                    // The next frame revalidates the plan and consumes the existing source check.
                    PendingCalculation::Schedule { .. } => ctx.request_repaint(),
                    PendingCalculation::Validate { action, .. } => self.validate_ai_action(action, ctx),
                    PendingCalculation::PrepareObject { .. } => {
                        if let Err(error)=self.ai_turn_still_valid() {
                            self.fail_ai_round(error,false);
                        } else {
                            self.continue_ai_tools(ctx,false);
                        }
                    }
                    PendingCalculation::Tool { call, sheet_revs, .. } => {
                        // poll_ai_calculation only returns observations from a current calculated view.
                        self.ai_adopt_pure_tab_reorder_if_allowed(&sheet_revs);
                        if let Err(conflict) = self.ai_turn_still_valid() {
                            self.fail_ai_round(format!("{conflict}，本轮已终止。"), false);
                        } else {
                            self.record_ai_tool_result(&call, label, result);
                            self.continue_ai_tools(ctx, false);
                        }
                    }
                    PendingCalculation::WriteBatch { calls, sheet_revs, .. } => {
                        self.ai_adopt_pure_tab_reorder_if_allowed(&sheet_revs);
                        if let Err(conflict) = self.ai_turn_still_valid() {
                            self.fail_ai_round(format!("{conflict}，本轮已终止。"), false);
                        } else {
                            self.record_ai_write_batch_results(&calls, result);
                            self.continue_ai_tools(ctx, false);
                        }
                    }
                    PendingCalculation::Reorder { .. }
                    | PendingCalculation::Structure { .. }
                    | PendingCalculation::Preflight { .. }
                    | PendingCalculation::ScheduleLoad { .. }
                    | PendingCalculation::ScheduleRecover
                    | PendingCalculation::ScheduleIo
                    | PendingCalculation::FillFormulaPrep { .. }
                    | PendingCalculation::StyleRangePrep { .. }
                    | PendingCalculation::Room { .. }
                    | PendingCalculation::PythonSandbox { .. } => unreachable!(),
                },
            }
            return;
        }
        while let Some(rx) = &self.ai.rx {
            match rx.try_recv() {
                Ok(StreamMsg::ReasoningDelta(text)) => {
                    if let Some(last) = self.ai.messages.last_mut() {
                        last.reasoning.push_str(&text);
                    }
                }
                Ok(StreamMsg::ContentDelta(text)) => {
                    // A tool call can follow prose claiming completion. In a room,
                    // show the final answer only after RoundDone identifies a tool-free
                    // response. Reasoning, tool progress and approvals still stream.
                    if self.net.is_none() && !self.doc.collab.room_lost
                        && let Some(last) = self.ai.messages.last_mut()
                    {
                        last.content.push_str(&text);
                    }
                }
                Ok(StreamMsg::RoundDone {
                    visible_content,
                    native_reasoning,
                    tool_calls,
                }) => {
                    self.ai.rx = None;
                    self.ai.cancel = None;
                    self.finish_ai_round(visible_content, native_reasoning, tool_calls, ctx);
                    break; // A follow-up round can already own a new receiver.
                }
                Ok(StreamMsg::ContextOverflow(error)) => {
                    if let Some(turn) = self.ai.active_round.as_mut() { turn.execution.time.end_model(); }
                    self.ai.rx = None;
                    self.ai.cancel = None;
                    self.handle_ai_context_overflow(error);
                    break;
                }
                Ok(StreamMsg::Failed(error)) => {
                    self.fail_ai_round(error, true);
                    break;
                }
                Err(TryRecvError::Disconnected) => {
                    self.fail_ai_round("模型请求线程意外退出，已保留收到的正文。".into(), true);
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
        }
    }

    fn finish_ai_round(
        &mut self,
        visible: String,
        native_reasoning: Option<String>,
        calls: Result<Vec<WireToolCall>, String>,
        ctx: &egui::Context,
    ) {
        if let Some(turn) = self.ai.active_round.as_mut() { turn.execution.time.end_model(); }
        self.validate_ai_action(TurnAction::Finish { visible, reasoning: native_reasoning, calls }, ctx);
    }

    fn ai_validation_needs_calculation(&self, turn: &ActiveTurn) -> bool {
        turn.revision.1 == self.workspace.wb_epoch
            && turn.gate.matches_workbook(self.doc_uid, &self.wb)
            && turn.revision.0 != self.doc_gen
            && self.ai_calculated_workbook().is_none()
            && (turn.reads.iter().any(|r| r.call.name != "inspect_workbook")
                || turn.footprint.iter().chain(&turn.python_reads).any(|f| f.values
                    && (f.hash.is_none() || self.ai_region_hash(f) != f.hash)))
    }

    fn validate_ai_action(&mut self, action: TurnAction, ctx: &egui::Context) {
        let Some(turn) = self.ai.active_round.as_ref() else {
            return;
        };
        if self.ai_validation_needs_calculation(turn)
            && let AiToolOutput::Calculating(job) = self.with_calculated_ai_view(
                ctx, Box::new(|_| (String::new(), JsonValue::Null)),
            )
        {
            self.ai.active_round.as_mut().unwrap().calculation = Some(PendingCalculation::Validate { action, job });
            self.ai.busy = true;
            self.ai.status_hint = "正在核对已读取的表格数据…".into();
            return;
        }
        if let Err(conflict) = self.ai_turn_still_valid() {
            self.fail_ai_round(format!("{conflict}，本轮已终止，请重新提问。"), false);
            return;
        }
        match action {
            TurnAction::Finish { visible, reasoning, calls } => self.apply_ai_round(visible, reasoning, calls, ctx),
            TurnAction::Confirm => self.continue_ai_tools(ctx, true),
            TurnAction::Retry => self.resume_failed_ai_round(),
        }
    }

    fn apply_ai_round(
        &mut self,
        visible: String,
        native_reasoning: Option<String>,
        calls: Result<Vec<WireToolCall>, String>,
        ctx: &egui::Context,
    ) {
        if matches!(&calls, Ok(calls) if calls.is_empty()) {
            if let Some(turn) = self.ai.active_round.as_mut()
                && turn.execution.needs_reminder()
            {
                turn.messages.push(json!({"role":"assistant","content":visible}));
                turn.messages.push(json!({"role":"user","content":"[程序提示] 仍有计划批次未完成，请按 next_batch 继续。若无法继续，明确报告未完成范围和原因。"}));
                self.next_ai_round();
                return;
            }
            if let Some(turn) = self.ai.active_round.as_mut()
                && !turn.local_recovery
                && let Some(hint) = turn.execution.recovery.reminder(&visible)
            {
                turn.messages.push(json!({"role":"assistant","content":visible}));
                turn.messages.push(json!({"role":"user","content":format!("[程序核验] 上次业务步骤没有成功。{hint} 仅修复失败项。依据不足时说明缺口并结束，不要重复原调用。")}));
                self.next_ai_round();
                return;
            }
            let mut visible = visible;
            let mut status = "已完成";
            if let Some(mut turn) = self.ai.active_round.take() {
                if let Some(summary) = turn.execution.business_plan.summary() {
                    visible.push_str(&format!("\n\n{summary}"));
                }
                if let Some(note) = turn.execution.completion_note() {
                    status = "本轮已结束，仍有待核对事项";
                    visible.push_str(&format!("\n\n{note}"));
                }
                if let Some(last) = self.ai.messages.last_mut() {
                    last.content = visible.clone();
                    turn.execution.finish_log(last);
                }
                if !business::plan::Plan::forget_requested(&turn.prompt)
                    && let Some(rules) = turn.execution.business_plan.confirmed_rules()
                {
                    self.ai.business_rules = Some(rules);
                }
                self.ai.remember(turn.prompt, visible);
            }
            self.ai.calc_base = None;
            self.ai.busy = false;
            self.ai.status_hint = status.into();
            return;
        }
        let doc_gen = self.doc_gen;
        let Some(turn) = self.ai.active_round.as_mut() else {
            return;
        };
        match calls {
            Err(error) => {
                if let Err(limit_err) = turn.guard.note_parse_error() {
                    if let Some(last) = self.ai.messages.last_mut() {
                        last.tool_logs.push(error);
                    }
                    self.fail_ai_round(limit_err, false);
                    return;
                }
                // A malformed batch performs no edits. Tell the model how to repair its next call.
                // Some chat templates only accept a system message at the start.
                turn.messages
                    .push(json!({"role":"assistant","content":visible}));
                turn.messages.push(json!({"role":"user","content":format!("[程序提示] 上一轮工具调用解析失败，整批未执行。请修正后重新调用。{error}")}));
                if let Some(last) = self.ai.messages.last_mut() {
                    last.tool_logs.push(error);
                }
                self.next_ai_round();
            }
            Ok(mut calls) => {
                if calls.len() != 1 && calls.iter().any(|c| c.spec.name == "run_python" && c.spec.arguments.get("repeat").is_some()) {
                    self.apply_ai_round(visible, native_reasoning, Err("连续计划必须单独调用，本轮未执行".into()), ctx);
                    return;
                }
                let mut ids: BTreeSet<_> = calls.iter().map(|c| c.id.clone()).collect();
                for (i, call) in calls.iter_mut().enumerate() {
                    if call.id.is_empty() {
                        let mut id = format!("call_{}_{}", self.ai.round, i);
                        while !ids.insert(id.clone()) {
                            id.push('_');
                        }
                        call.id = id;
                    }
                }
                // Keep the exact structured tool and call ID on the wire. Translate
                // before preflight so approvals display the actual executable code.
                let wire_calls: Vec<_> = calls.iter().map(WireToolCall::as_json).collect();
                if turn.execution.attachment_job.is_some() || calls.iter().any(|c| business::plan::Job::recognizes(&c.spec.name)) {
                    let lowered = match (turn.execution.attachment_job, calls.as_mut_slice()) {
                        (Some(job), [call]) => job.lower(&call.spec.name, &call.spec.arguments),
                        _ => Err("仅在附件任务中单独提交一次业务调用".into()),
                    };
                    match lowered {
                        Ok(arguments) => calls[0].spec = ToolCallSpec { name: "run_python".into(), arguments },
                        Err(reason) => {
                            self.apply_ai_round(visible, native_reasoning, Err(reason), ctx);
                            return;
                        }
                    }
                }
                turn.guard.begin_batch(&calls, doc_gen);
                let mut message =
                    json!({"role":"assistant","content":visible,"tool_calls":wire_calls});
                if let Some(reasoning) = native_reasoning {
                    message["reasoning_content"] = json!(reasoning);
                }
                turn.messages.push(message);
                turn.pending_calls = calls.into();
                self.continue_ai_tools(ctx, false);
            }
        }
    }

    pub(super) fn ai_front_pending_call(&self) -> Option<&ToolCallSpec> {
        self.ai
            .active_round
            .as_ref()
            .and_then(|t| t.pending_calls.front())
            .map(|call| &call.spec)
    }

    pub(super) fn pending_confirmation_allows_auto(&self) -> bool {
        self.ai
            .active_round
            .as_ref()
            .and_then(|t| t.pending_calls.front())
            .is_some_and(|call| {
                !self.ai_call_requires_confirmation_in_mode(&call.spec, AiExecutionMode::Auto)
            })
    }

    /// 实时切换 AI 执行模式（手动 / 自动 / 跳过确认）。
    /// 手动与自动模式持久化写入 `ai.ini`；跳过确认模式仅在当前会话内生效（不持久化到磁盘），
    /// 并在当前存在待确认操作且新模式允许自动放行时立即批准继续执行。
    pub(crate) fn set_ai_execution_mode(&mut self, mode: AiExecutionMode, ctx: &egui::Context) {
        self.set_ai_execution_mode_with_persist(mode, true, ctx);
    }

    /// 切换 AI 执行模式；`persist == false` 时仅对当前会话生效，不改写 `ai.ini` 或已保存的默认模式。
    pub(crate) fn set_ai_execution_mode_with_persist(
        &mut self,
        mode: AiExecutionMode,
        persist: bool,
        ctx: &egui::Context,
    ) {
        let changed = self.ai.cfg.execution_mode != mode;
        self.ai.pending_turbo_confirm = None;
        self.ai.cfg.execution_mode = mode;
        self.ai.draft_cfg.execution_mode = mode;
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.cfg.execution_mode = mode;
        }
        if persist && mode != AiExecutionMode::Turbo {
            let persisted_changed = self.ai.persisted_exec_mode != mode;
            self.ai.persisted_exec_mode = mode;
            if changed || persisted_changed {
                self.ai.cfg.save();
            }
        }
        if self.ai.confirmation_label.is_some() {
            let can_auto_approve = self
                .ai
                .active_round
                .as_ref()
                .and_then(|t| t.pending_calls.front())
                .is_some_and(|call| !self.ai_call_requires_confirmation_in_mode(&call.spec, mode));
            if can_auto_approve {
                self.answer_ai_confirmation(true, ctx);
                return;
            }
        }
        if changed && !self.ai.busy {
            self.ai.status_hint = match (mode, persist) {
                (AiExecutionMode::Confirm, _) => "已切换至手动模式",
                (AiExecutionMode::Auto, true) => "已切换至自动模式",
                (AiExecutionMode::Auto, false) => {
                    "已切换为本次会话自动模式（重启后恢复已保存模式）"
                }
                (AiExecutionMode::Turbo, _) => {
                    "已开启跳过确认（仅本次会话，高风险操作将免确认执行）"
                }
            }
            .into();
        }
    }

    pub(crate) fn answer_ai_confirmation(&mut self, approved: bool, ctx: &egui::Context) {
        if self.ai.confirmation_label.is_none() {
            return;
        }
        self.ai.confirmation_label = None;
        self.ai.pending_python = None;
        if !approved {
            self.fail_ai_round("已取消待确认的操作，本轮剩余工具未执行。".into(), false);
            return;
        }
        if self.ai.bound_doc_uid != Some(self.doc_uid) || self.ai.active_round.is_none() {
            self.fail_ai_round("工作簿在等待确认时已切换，操作已终止。".into(), false);
            return;
        }
        // The card showed resolved targets; they are part of the footprint.
        self.validate_ai_action(TurnAction::Confirm, ctx);
    }

    fn continue_ai_tools(&mut self, ctx: &egui::Context, approved: bool) {
        self.continue_ai_tools_checked(ctx, approved, None);
    }

    fn continue_ai_tools_checked(&mut self, ctx: &egui::Context, mut approved: bool, mut checked: Option<WireToolCall>) {
        if !approved && let Some(turn) = self.ai.active_round.as_mut() {
            if turn.plan.is_some() {
                self.advance_ai_schedule(ctx);
                return;
            }

        }
        loop {
            let Some(turn) = self.ai.active_round.as_mut() else {
                return;
            };
            let view = turn.view;
            if turn.local_recovery && checked.is_none() && turn.pending_calls.is_empty() {
                self.ai.schedule_board.poll(ctx);
                if self.ai.schedule_board.saving() {
                    turn.calculation = Some(PendingCalculation::ScheduleIo);
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    return;
                }
                if let Some(err) = self.ai.schedule_board.take_write_error() {
                    self.fail_ai_round(format!("保存任务进度失败：{err}"), false);
                    return;
                }
                let summary = self.ai.schedule_board.progress.as_ref()
                    .map(|p| format!("{}，已执行 {} / {} {}。请核对工作簿和输出文件。",p.stage,p.done,p.total,p.unit))
                    .unwrap_or_else(|| "未恢复，请核对任务记录。".to_owned());
                self.apply_ai_round(summary, None, Ok(Vec::new()), ctx);
                return;
            }
            if checked.is_none() && turn.pending_calls.is_empty() {
                self.ai.schedule_board.poll(ctx);
                if self.ai.schedule_board.write_pending() {
                    turn.calculation = Some(PendingCalculation::ScheduleIo);
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    return;
                }
                if let Some(err) = self.ai.schedule_board.take_write_error() {
                    self.fail_ai_round(format!("保存任务进度失败：{err}"), false);
                    return;
                }
            }
            let preflighted = checked.is_some();
            let Some(mut call) = checked.take().or_else(|| turn.pending_calls.pop_front()) else {
                let verdict = turn.guard.finish_batch(self.doc_gen);
                match verdict {
                    LoopVerdict::Continue => self.next_ai_round(),
                    LoopVerdict::Nudge(hint) => {
                        turn.messages.push(json!({"role": "user", "content": hint}));
                        self.next_ai_round();
                    }
                    LoopVerdict::Break(reason) => {
                        self.fail_ai_round(reason, false);
                    }
                }
                return;
            };
            if !std::mem::take(&mut approved) {
                if !preflighted && call.spec.name == "run_python" {
                    if call.spec.arguments.get("repeat").is_none()
                        && let Err(error) = turn.execution.preflight(&call.spec.arguments)
                    {
                        let code = if turn.execution.blocked(&call.spec.arguments) { "source_changed" } else { "batch_order" };
                        self.record_ai_observation(call.id, format!("未执行：{error}"),
                            json!({"ok":false,"error":error,"error_code":code,"executed":false}));
                        continue;
                    }
                    // Nothing from Python is evaluated before the existing confirmation flow.
                    let warm = turn.sandbox_session.is_some() && call.spec.arguments.get("repeat").is_none();
                    let started = std::time::Instant::now();
                    let prior = warm.then(|| turn.execution.shadowed.clone());
                    let code = call.spec.arguments["code"].as_str().unwrap_or_default().to_owned();
                    let revision = self.ai_calc_revision();
                    let mounts = self.ai.sandbox_mounts.clone();
                    let paths = mounts.clone();
                    let sheets: Vec<_> = self.wb.sheets.iter().map(|s|s.name.clone()).collect();
                    let (tx, rx) = mpsc::channel();
                    let cancel = crate::ai_sandbox::SandboxCancel::new();
                    let stop = cancel.clone();
                    let wake = ctx.clone();
                    std::thread::spawn(move || {
                        let result = crate::ai_sandbox::preflight::check(&code, &sheets, &paths, prior, &stop);
                        let _ = tx.send(result);
                        wake.request_repaint();
                    });
                    self.ai.active_round.as_mut().unwrap().calculation = Some(PendingCalculation::Preflight {
                        call, job: PythonPreflight { rx, cancel, revision, started, mounts },
                    });
                    self.ai.status_hint = "正在预检 Python 语法、参数和来源…".into();
                    return;
                }
                if let Err(error) = self.pin_ai_call(view, &mut call.spec) {
                    self.record_ai_observation(call.id, error.clone(), json!({"ok":false,"error":error}));
                    continue;
                }
                if call.spec.name == "verify_workbook_result" && self.ai_calculated_workbook().is_none()
                    && let AiToolOutput::Calculating(job) = self.with_calculated_ai_view(
                        ctx, Box::new(|_| (String::new(), JsonValue::Null)))
                {
                    let turn = self.ai.active_round.as_mut().unwrap();
                    turn.pending_calls.push_front(call);
                    turn.calculation = Some(PendingCalculation::PrepareObject { job });
                    self.ai.status_hint = "正在重算核对区域…".into();
                    return;
                }
                if matches!(call.spec.name.as_str(), "manage_pivot" | "manage_chart") {
                    if self.ai_calculated_workbook().is_none()
                        && let AiToolOutput::Calculating(job) =
                            self.with_calculated_ai_view(ctx, Box::new(|_| (String::new(), JsonValue::Null)))
                    {
                        let turn = self.ai.active_round.as_mut().unwrap();
                        turn.pending_calls.push_front(call);
                        turn.calculation = Some(PendingCalculation::PrepareObject { job });
                        self.ai.status_hint = "正在核对分析数据的公式结果".into();
                        return;
                    }
                    match workbook_commands::prepare_ai_object(self, &call.spec, ctx) {
                        Ok(rx) => {
                            self.ai.object_job = Some(ObjectPreviewJob {
                                rx,
                                revision: self.ai_calc_revision(),
                            });
                            self.ai
                                .active_round
                                .as_mut()
                                .unwrap()
                                .pending_calls
                                .push_front(call);
                            self.ai.status_hint = "正在后台生成图表或数据透视表预览".into();
                            return;
                        }
                        Err(error) => {
                            self.record_ai_observation(
                                call.id,
                                error.clone(),
                                json!({"ok":false,"error":error}),
                            );
                            continue;
                        }
                    }
                }
                let mut workbook_preview = None;
                let mut staged = (|| {
                    if workbook_commands::TOOLS.contains(&call.spec.name.as_str()) {
                        let (label, preview) = self.stage_ai_workbook_command(&call.spec)?;
                        if !self.ai_call_requires_confirmation_in_mode(
                            &call.spec,
                            self.ai.cfg.execution_mode,
                        ) {
                            Ok(None)
                        } else {
                            workbook_preview = Some(preview);
                            Ok(Some(label))
                        }
                    } else {
                        self.stage_ai_confirmation(&mut call.spec)
                    }
                })();
                if staged.is_ok() && call.spec.name == "run_python" && call.spec.arguments.get("repeat").is_some() {
                    self.ai.schedule_board.reload_with_ctx(self.wb.path.as_deref(), ctx);
                    if self.ai.schedule_board.loading() {
                        self.ai.active_round.as_mut().unwrap().calculation =
                            Some(PendingCalculation::ScheduleLoad { call });
                        self.ai.status_hint = "正在加载本机任务进度…".into();
                        ctx.request_repaint_after(std::time::Duration::from_millis(16));
                        return;
                    }
                    staged = self.stage_ai_schedule(&call).map(Some);
                }
                match staged {
                    Ok(Some(label)) => {
                        if call.spec.name == "run_python" {
                            let code = call
                                .spec
                                .arguments
                                .get("code")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("")
                                .to_owned();
                            self.refresh_ai_baseline();
                            if let Some(turn) = self.ai.active_round.as_mut() {
                                turn.pending_calls.push_front(call);
                            }
                            self.ai.pending_command_revision = Some(self.ai_calc_revision());
                            self.ai.preview_revision = None;
                            self.ai.pending_preview = None;
                            self.ai.pending_python = Some(PendingPythonConfirm {
                                summary: label.clone(),
                                code,
                                code_open: true,
                            });
                            self.ai.confirmation_label = Some(label);
                            self.ai.status_hint = "正在等待你确认执行 Python 脚本".into();
                            return;
                        }
                        // Guard the cells shown on the card until the user answers.
                        let background = self.start_reorder_diff(&call.spec, &label, ctx);
                        let preview = if background.is_none() {
                            workbook_preview.or_else(|| self.build_ai_pending_preview(&call.spec))
                        } else {
                            None
                        };
                        if background.is_none() && preview.is_none() {
                            let error = "无法为该目标生成有效变更预览，请检查范围及参数";
                            self.record_ai_observation(call.id,error.into(),json!({"ok":false,"error":error}));
                            continue;
                        }
                        let strict = background.is_some()
                            || workbook_commands::TOOLS.contains(&call.spec.name.as_str())
                            || matches!(
                                call.spec.name.as_str(),
                                "manage_comments" | "manage_sheet" | "style_range"
                            )
                            || preview.as_ref().is_some_and(|p| p.cells.len() >= 512)
                            || call.spec.arguments["op"].as_str() == Some("highlight_duplicates");
                        if !strict {
                            self.note_ai_footprint(&call.spec, &JsonValue::Null);
                        }
                        self.refresh_ai_baseline();
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.pending_calls.push_front(call);
                        }
                        self.ai.pending_command_revision = strict.then(|| self.ai_calc_revision());
                        self.ai.preview_revision = Some(self.ai_calc_revision());
                        if let Some(job) = background {
                            self.ai.diff_job = Some(job);
                            self.ai.status_hint = "正在生成排序或去重的前后值预览…".into();
                            return;
                        }
                        self.ai.confirmation_label = Some(label);
                        self.ai.pending_preview = preview.map(Arc::new);
                        self.ai.status_hint = "正在等待你确认表格操作".into();
                        return;
                    }
                    Err(error) => {
                        if self.ai.active_round.as_ref().is_some_and(|t|t.local_recovery) {
                            self.fail_ai_round(error, false);
                            return;
                        }
                        self.record_ai_observation(
                            call.id,
                            error.clone(),
                            json!({"ok":false,"error":error}),
                        );
                        continue;
                    }
                    Ok(None) => {}
                }
            } else {
                if self.ai.pending_command_revision.take().is_some_and(|rev|rev != self.ai_calc_revision()) {
                    self.fail_ai_round("预览后工作簿已修改，请重新生成操作预览".into(), false);
                    return;
                }
                let expected = self.ai.pending_preview.take();
                if self.ai.preview_revision.take().is_some_and(|rev|rev != self.ai_calc_revision())
                    && expected.as_deref() != self.build_ai_pending_preview(&call.spec).as_ref()
                {
                    self.fail_ai_round("预览内容已变化，请重新确认".into(),false);
                    return;
                }
                if call.spec.name == "style_range"
                && Self::style_range_needs_async(&call.spec.arguments)
            {
                let first_sheet = self.ai_read_sheet(&call.spec);
                let before_rev = self.ai_calc_revision();
                match self.start_ai_style_range_prep(&call.spec.arguments, ctx) {
                    Ok((rx, cancel, sheet_id, expected_has_net)) => {
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.calculation = Some(PendingCalculation::StyleRangePrep {
                                call,
                                sheet: first_sheet,
                                job: StyleRangePrepJob {
                                    rx,
                                    cancel,
                                    expected_revision: before_rev,
                                    sheet_id,
                                    expected_has_net,
                                    started: std::time::Instant::now(),
                                },
                            });
                        }
                        self.ai.status_hint = "正在后台准备批量样式…".into();
                        ctx.request_repaint_after(std::time::Duration::from_millis(16));
                        return;
                    }
                    Err((label, result)) => {
                        self.record_ai_tool_result(&call, label, result);
                        continue;
                    }
                }
            }
            if call.spec.name == "edit_structure" { self.approve_ai_native_structure(&call.spec); }
                if let Some(plan) = self.ai.pending_object.take() {
                    let checkpoint = self.undo.checkpoint();
                    let (label,result) = plan.apply(self);
                    if let Some(id) = result.get("pending_room_tx").and_then(JsonValue::as_u64) {
                        self.wait_ai_room(call, label, result, id, None);
                        return;
                    }
                    if let Some(last) = self.ai.messages.last_mut() {
                        last.undo_ids.extend(self.undo.ids_since(checkpoint));
                    }
                    self.record_ai_tool_result(&call,label,result);
                    continue;
                }
            }
            if call.spec.name == "run_python" {
                if call.spec.arguments.get("repeat").is_some() {
                    self.advance_ai_schedule(ctx);
                    return;
                }
                self.start_ai_python_sandbox(call, ctx);
                return;
            }
            if matches!(call.spec.name.as_str(), "set_cells" | "fill_formula_range") {
                let first_sheet = self.ai_read_sheet(&call.spec);
                let before_rev = self.ai_calc_revision();
                if call.spec.name == "fill_formula_range"
                    && Self::fill_formula_range_needs_async(&call.spec.arguments)
                {
                    match self.start_ai_fill_formula_prep(&call.spec.arguments, ctx) {
                        Ok((rx, cancel, sheet_id)) => {
                            if let Some(turn) = self.ai.active_round.as_mut() {
                                turn.calculation = Some(PendingCalculation::FillFormulaPrep {
                                    call,
                                    sheet: first_sheet,
                                    job: FillFormulaPrepJob {
                                        rx,
                                        cancel,
                                        expected_revision: before_rev,
                                        sheet_id,
                                        started: std::time::Instant::now(),
                                    },
                                });
                            }
                            self.ai.status_hint = "正在后台准备批量公式…".into();
                            ctx.request_repaint_after(std::time::Duration::from_millis(16));
                            return;
                        }
                        Err((label, result)) => {
                            self.record_ai_tool_result(&call, label, result);
                            continue;
                        }
                    }
                }
                let commit_start = std::time::Instant::now();
                let (first_written, mut all_touched) =
                    match self.apply_ai_write_tool(&call.spec, true) {
                        Ok(ok) => ok,
                        Err((label, result)) => {
                            self.record_ai_tool_result(&call, label, result);
                            continue;
                        }
                    };
                let mut batch = vec![(call, first_sheet, first_written)];
                loop {
                    let Some(mut next_spec) = self
                        .ai
                        .active_round
                        .as_ref()
                        .and_then(|t| t.pending_calls.front())
                        .filter(|c| {
                            matches!(c.spec.name.as_str(), "set_cells" | "fill_formula_range")
                                && !(c.spec.name == "fill_formula_range"
                                    && Self::fill_formula_range_needs_async(&c.spec.arguments))
                        })
                        .map(|c| c.spec.clone())
                    else {
                        break;
                    };
                    let can_batch = self
                        .pin_ai_call(view, &mut next_spec)
                        .and_then(|()| self.stage_ai_confirmation(&mut next_spec));
                    if !matches!(can_batch, Ok(None)) {
                        break;
                    }
                    let Ok((written_n, touched_n)) = self.apply_ai_write_tool(&next_spec, true)
                    else {
                        break;
                    };
                    let Some(mut next_call) = self
                        .ai
                        .active_round
                        .as_mut()
                        .and_then(|t| t.pending_calls.pop_front())
                    else {
                        break;
                    };
                    next_call.spec = next_spec;
                    let next_sheet = self.ai_read_sheet(&next_call.spec);
                    all_touched.extend(touched_n);
                    batch.push((next_call, next_sheet, written_n));
                }
                if let Some(turn) = self.ai.active_round.as_mut() {
                    turn.execution.time.commit += commit_start.elapsed();
                }
                if batch.len() > 1 {
                    let mut seen = HashSet::with_capacity(all_touched.len());
                    all_touched.retain(|k| seen.insert(*k));
                }
                let recalc_start = std::time::Instant::now();
                self.fast_recalc_cells(&all_touched);
                if let Some(turn) = self.ai.active_round.as_mut() {
                    turn.execution.time.recalc += recalc_start.elapsed();
                }
                {
                    let refs: Vec<(u64, &[(u32, u32)])> = batch
                        .iter()
                        .map(|(_, _, w)| (w.sheet_id, w.keys.as_slice()))
                        .collect();
                    self.note_ai_written_batch(before_rev, &refs);
                }
                if batch.len() == 1 {
                    let (call, sheet, written) = batch.pop().unwrap();
                    match self.with_calculated_ai_view(
                        ctx,
                        Box::new(move |view| written.result(view.wb)),
                    ) {
                        AiToolOutput::Ready(label, result) => {
                            self.record_ai_tool_result(&call, label, result);
                        }
                        AiToolOutput::Calculating(calculation) => {
                            self.note_ai_footprint(&call.spec, &JsonValue::Null);
                            self.refresh_ai_baseline();
                            let sheet_revs = self.ai_sheet_revs_now();
                            if let Some(turn) = self.ai.active_round.as_mut() {
                                turn.awaiting_write_results = true;
                                turn.calculation = Some(PendingCalculation::Tool {
                                    call,
                                    job: calculation,
                                    sheet,
                                    sheet_revs,
                                });
                            }
                            self.ai.status_hint = "正在核对表格计算结果…".into();
                            return;
                        }
                        AiToolOutput::Reordering { .. } => unreachable!(),
                    }
                } else {
                    let mut calls = Vec::with_capacity(batch.len());
                    let mut writtens = Vec::with_capacity(batch.len());
                    for (c, sh, w) in batch {
                        calls.push((c, sh));
                        writtens.push(w);
                    }
                    let writtens = Arc::new(writtens);
                    match self.with_calculated_ai_view(
                        ctx,
                        Box::new(move |view| {
                            let items: Vec<JsonValue> = writtens
                                .iter()
                                .map(|w| {
                                    let (lbl, res) = w.result(view.wb);
                                    json!({"label": lbl, "result": res})
                                })
                                .collect();
                            (String::new(), JsonValue::Array(items))
                        }),
                    ) {
                        AiToolOutput::Ready(_, result) => {
                            self.record_ai_write_batch_results(&calls, result);
                        }
                        AiToolOutput::Calculating(calculation) => {
                            for (c, _) in &calls {
                                self.note_ai_footprint(&c.spec, &JsonValue::Null);
                            }
                            self.refresh_ai_baseline();
                            let sheet_revs = self.ai_sheet_revs_now();
                            if let Some(turn) = self.ai.active_round.as_mut() {
                                turn.awaiting_write_results = true;
                                turn.calculation = Some(PendingCalculation::WriteBatch {
                                    calls,
                                    sheet_revs,
                                    job: calculation,
                                });
                            }
                            self.ai.status_hint = "正在核对表格计算结果…".into();
                            return;
                        }
                        AiToolOutput::Reordering { .. } => unreachable!(),
                    }
                }
                continue;
            }
            if call.spec.name == "style_range"
                && Self::style_range_needs_async(&call.spec.arguments)
            {
                let first_sheet = self.ai_read_sheet(&call.spec);
                let before_rev = self.ai_calc_revision();
                match self.start_ai_style_range_prep(&call.spec.arguments, ctx) {
                    Ok((rx, cancel, sheet_id, expected_has_net)) => {
                        if let Some(turn) = self.ai.active_round.as_mut() {
                            turn.calculation = Some(PendingCalculation::StyleRangePrep {
                                call,
                                sheet: first_sheet,
                                job: StyleRangePrepJob {
                                    rx,
                                    cancel,
                                    expected_revision: before_rev,
                                    sheet_id,
                                    expected_has_net,
                                    started: std::time::Instant::now(),
                                },
                            });
                        }
                        self.ai.status_hint = "正在后台准备批量样式…".into();
                        ctx.request_repaint_after(std::time::Duration::from_millis(16));
                        return;
                    }
                    Err((label, result)) => {
                        self.record_ai_tool_result(&call, label, result);
                        continue;
                    }
                }
            }
            if call.spec.name == "edit_structure"
                && self.ai.cfg.execution_mode == AiExecutionMode::Turbo
            {
                self.approve_ai_native_structure(&call.spec);
            }
            let sheet = self.ai_read_sheet(&call.spec);
            let before = self.doc_gen;
            let started = std::time::Instant::now();
            let output = match call.spec.name.as_str() {
                "search_cells" => self.start_ai_search_cells(ctx, &call.spec.arguments),
                "eval_preview" => self.start_ai_eval_preview(ctx, &call.spec.arguments),
                _ => self.execute_ai_tool(&call.spec, ctx),
            };
            if before != self.doc_gen && let Some(turn) = self.ai.active_round.as_mut() {
                turn.execution.time.commit += started.elapsed();
            }
            match output {
                AiToolOutput::Ready(label, result) => {
                    if matches!(call.spec.name.as_str(), "manage_sheet" | "manage_chart")
                        && let Some(id) = result.get("pending_room_tx").and_then(JsonValue::as_u64)
                    {
                        self.wait_ai_room(call, label, result, id, None);
                        return;
                    }
                    if result["pending_structure"] == true && call.spec.name == "edit_structure" {
                        let Some(receipt) = self.ai.structure_receipt.clone() else {
                            self.fail_ai_round("无法核对本次结构操作的协作回执".into(), false);
                            return;
                        };
                        self.ai.active_round.as_mut().unwrap().calculation =
                            Some(PendingCalculation::Structure { call, label, result, receipt,stop_after_receipt:false });
                        self.ai.status_hint = "正在等待协作主持人确认行列变更".into();
                        return;
                    }
                    self.record_ai_tool_result(&call, label, result)
                }
                AiToolOutput::Calculating(calculation) => {
                    // Writes have already happened; calculation only reads back their results.
                    // Protect the written inputs while the calculation is running.
                    let wrote_cells = matches!(call.spec.name.as_str(), "set_cells" | "fill_formula_range");
                    if wrote_cells {
                        self.note_ai_footprint(&call.spec, &JsonValue::Null);
                        self.refresh_ai_baseline();
                    }
                    let sheet_revs = self.ai_sheet_revs_now();
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        turn.awaiting_write_results = wrote_cells;
                        turn.calculation = Some(PendingCalculation::Tool {
                            call,
                            job: calculation,
                            sheet,
                            sheet_revs,
                        });
                    }
                    self.ai.status_hint = "正在核对表格计算结果…".into();
                    return;
                }
                AiToolOutput::Reordering {
                    sheet_id,
                    op_desc,
                    range_lbl,
                    undo_checkpoint,
                    before_gen,
                } => {
                    // Guard observed footprint prior to reorder; poll_ai will refresh baseline once poll_reorder finishes.
                    self.note_ai_footprint(&call.spec, &JsonValue::Null);
                    self.refresh_ai_baseline();
                    let gate = self
                        .ai_sheet_by_identity(sheet_id)
                        .and_then(|si| crate::bg_gate::CoordGate::sheet(self.doc_uid, &self.wb, si))
                        .unwrap_or_else(|| crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb));
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        turn.calculation = Some(PendingCalculation::Reorder {
                            call,
                            sheet_id,
                            gate,
                            op_desc: op_desc.clone(),
                            range_lbl,
                            undo_checkpoint,
                            before_gen,
                        });
                    }
                    self.ai.status_hint = format!("正在执行{op_desc}…");
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    return;
                }
            }
        }
    }

    /// Fill omitted sheet and range arguments from the view the model was given.
    pub(super) fn pin_ai_call(&self, view: AiView, call: &mut ToolCallSpec) -> Result<(), String> {
        let name = call.name.as_str();
        // Search without a sheet covers the workbook. An explicitly empty name means
        // the active sheet; bind it to the view the model was given.
        let search_active = matches!(name, "search_cells" | "inspect_comments")
            && call.arguments["sheet"].as_str().is_some_and(|s| s.trim().is_empty());
        let takes_sheet = workbook_commands::TOOLS.contains(&name) || matches!(
            name,
            "inspect_workbook"
                | "inspect_sheet"
                | "profile_columns"
                | "verify_workbook_result"
                | "eval_preview"
                | "set_cells"
                | "fill_formula_range"
                | "style_range"
                | "data_operation"
                | "manage_comments"
        );
        let Some(args) = call.arguments.as_object_mut().filter(|_| takes_sheet || search_active) else {
            return Ok(());
        };
        let omitted = |value: Option<&JsonValue>| {
            value.is_none_or(|v| v.is_null() || v.as_str().is_some_and(|s| s.trim().is_empty()))
        };
        let label = range_label((view.rect.0, view.rect.1), (view.rect.2, view.rect.3));
        if omitted(args.get("sheet")) {
            let index = self
                .ai_sheet_by_identity(view.sheet)
                .ok_or("提问时的活动工作表已不存在")?;
            args.insert("sheet".into(), json!(self.wb.sheet(index).name));
            if name == "inspect_workbook" {
                args.insert("selection".into(), json!(label));
            }
        } else if args.get("sheet").is_some_and(|v| !v.is_string()) {
            return Err("工作表名称无效".into());
        }
        if name == "inspect_workbook" {
            let index = self.resolve_sheet_index(args.get("sheet").and_then(JsonValue::as_str))
                .ok_or("未找到指定工作表")?;
            if args.get("selection").and_then(JsonValue::as_str).and_then(checked_ai_range).is_none() {
                let rect = if self.wb.sheet(index).identity == view.sheet {
                    view.rect
                } else {
                    (0, 0, 0, 0)
                };
                args.insert("selection".into(), json!(range_label((rect.0, rect.1), (rect.2, rect.3))));
            }
        }
        if name == "data_operation" && omitted(args.get("range")) {
            args.insert("range".into(), json!(label));
        }
        Ok(())
    }

    /// Regions a finished (or staged) call depends on.
    fn ai_tool_footprint(&self, call: &ToolCallSpec, result: &JsonValue) -> Vec<(u64, FootprintTarget)> {
        let args = &call.arguments;
        let sheet = |name: &JsonValue| name.as_str().and_then(|n| self.resolve_sheet_index(Some(n)));
        let identity = |index: usize| self.wb.sheet(index).identity;
        let mut regions = Vec::new();
        match call.name.as_str() {
            "inspect_sheet" => {
                let rect = result["range"].as_str().and_then(checked_ai_range);
                if let (Some(si), Some(rect)) = (sheet(&result["sheet"]), rect) {
                    regions.push((identity(si), FootprintTarget::Rect(rect)));
                }
            }
            "set_cells" => {
                if let Some(si) = sheet(&args["sheet"]) {
                    let mut coords: Vec<(u32, u32)> = args["edits"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|edit| edit["cell"].as_str().and_then(checked_address))
                        .collect();
                    if !coords.is_empty() {
                        coords.sort_unstable();
                        coords.dedup();
                        let target = if coords.len() == 1 {
                            let (r, c) = coords[0];
                            FootprintTarget::Rect((r, c, r, c))
                        } else {
                            let (mut r1, mut c1) = coords[0];
                            let (mut r2, mut c2) = (r1, c1);
                            for &(r, c) in coords.iter().skip(1) {
                                r1 = r1.min(r);
                                c1 = c1.min(c);
                                r2 = r2.max(r);
                                c2 = c2.max(c);
                            }
                            let area = u64::from(r2 - r1 + 1) * u64::from(c2 - c1 + 1);
                            if area == coords.len() as u64 {
                                FootprintTarget::Rect((r1, c1, r2, c2))
                            } else {
                                FootprintTarget::Cells(coords)
                            }
                        };
                        regions.push((identity(si), target));
                    }
                }
            }
            "fill_formula_range" | "data_operation" => {
                let rect = args["range"].as_str().and_then(checked_ai_range);
                if let (Some(si), Some(rect)) = (sheet(&args["sheet"]), rect) {
                    regions.push((identity(si), FootprintTarget::Rect(rect)));
                }
            }
            _ => {}
        }
        regions
    }

    fn note_ai_footprint(&mut self, call: &ToolCallSpec, result: &JsonValue) {
        let regions = self.ai_tool_footprint(call, result);
        let Some(turn) = self.ai.active_round.as_mut() else {
            return;
        };
        let values = !result.is_null();
        let mut known: HashSet<_> = turn
            .footprint
            .iter()
            .map(|f| (f.sheet, f.target.clone(), f.values))
            .collect();
        for (sheet, target) in regions {
            if known.insert((sheet, target.clone(), values)) {
                turn.footprint.push(Footprint {
                    sheet,
                    target,
                    values,
                    hash: None,
                    snap: std::cell::RefCell::new(None),
                });
            }
        }
    }

    fn ai_region_hash(&self, f: &Footprint) -> Option<u64> {
        self.ai_region_hash_with_snaps(f, None)
    }

    fn ai_region_hash_with_snaps(
        &self,
        f: &Footprint,
        shared_snaps: Option<&mut std::collections::HashMap<(u64, bool), std::rc::Rc<FootprintSnap>>>,
    ) -> Option<u64> {
        let calculated = self.ai_calculated_workbook();
        let wb = if f.values { calculated.unwrap_or(&self.wb) } else { &self.wb };
        let index = wb.sheets.iter().position(|s| s.identity == f.sheet)?;
        let sh = wb.sheet(index);
        let calc_flag = calculated.is_some();
        let date_1904 = wb.date_system.is_1904();
        if let Some((cached_hash, ref prior)) = *f.snap.borrow()
            && prior.sheet.name == sh.name
            && prior.calculated == calc_flag
            && (!f.values || prior.date_1904 == date_1904)
            && (!f.values || calc_flag || sh.spilled.is_empty())
        {
            let cells_same = sh.cell_version() == prior.sheet.cell_version()
                || match &f.target {
                    FootprintTarget::Rect(rect) => {
                        sh.same_cells_in(&prior.sheet, &[*rect], true)
                            && sh.same_cells_in(&prior.sheet, &[*rect], false)
                    }
                    FootprintTarget::Cells(_) => false,
                };
            let styles_same = !f.values
                || (sh.display_style_revision() == prior.sheet.display_style_revision()
                    && wb.styles.get(0).format == prior.styles.get(0).format)
                || match &f.target {
                    FootprintTarget::Rect(rect) => {
                        sh.same_display_styles_in(&prior.sheet, &[*rect], &wb.styles, &prior.styles)
                    }
                    FootprintTarget::Cells(_) => false,
                };
            if cells_same && styles_same {
                return cached_hash;
            }
        }
        let computed = target_hash(wb, index, &f.target, f.values, calc_flag);
        let snap = if let Some(snaps) = shared_snaps {
            snaps
                .entry((f.sheet, f.values))
                .or_insert_with(|| {
                    std::rc::Rc::new(FootprintSnap {
                        sheet: sh.search_snapshot(),
                        styles: wb.styles.clone(),
                        calculated: calc_flag,
                        date_1904,
                    })
                })
                .clone()
        } else {
            std::rc::Rc::new(FootprintSnap {
                sheet: sh.search_snapshot(),
                styles: wb.styles.clone(),
                calculated: calc_flag,
                date_1904,
            })
        };
        *f.snap.borrow_mut() = Some((computed, snap));
        computed
    }

    fn ai_read_sheet(&self, call: &ToolCallSpec) -> Option<u64> {
        let name = call.arguments["sheet"].as_str()?;
        self.resolve_sheet_index(Some(name)).map(|index| self.wb.sheet(index).identity)
    }

    fn ai_search_hash_incremental(
        &self,
        read: &ReadObservation,
        wb: &sheetcore::Workbook,
    ) -> Option<u64> {
        const HIT_LIMIT: usize = 30;
        const BAND_ROWS: u32 = sheetcore::store::PAGE_ROWS;
        let query = read
            .call
            .arguments
            .get("query")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if query.is_empty() {
            let view = WorkbookToolView { wb, sheet_idx: self.sheet_idx };
            let (_, result) = view.tool_search_cells(&read.call.arguments);
            return Some(read_hash(&result));
        }
        let target_sheets: Vec<usize> =
            match read.call.arguments.get("sheet").and_then(|v| v.as_str()) {
                Some(name) => {
                    match (WorkbookToolView { wb, sheet_idx: self.sheet_idx })
                        .resolve_sheet_index(Some(name))
                    {
                        Some(i) => vec![i],
                        None => {
                            return Some(read_hash(
                                &json!({"ok": false, "error": "未找到工作表"}),
                            ));
                        }
                    }
                }
                None => (0..wb.sheets.len()).collect(),
            };
        let mut cache_ref = read.cache.borrow_mut();
        if !matches!(&*cache_ref, ReadCache::Search { .. }) {
            *cache_ref = ReadCache::Search {
                prepared: super::sheet_results::PreparedSearchQuery::new(query),
                sheets: Vec::new(),
            };
        }
        let ReadCache::Search { prepared, sheets: cached_sheets } = &mut *cache_ref else {
            unreachable!()
        };
        let mut old_sheets = std::mem::take(cached_sheets);
        let mut next_sheets = Vec::with_capacity(target_sheets.len().max(old_sheets.len()));
        let mut hits = Vec::with_capacity(HIT_LIMIT);
        let mut has_more = false;

        'sheets: for si in target_sheets {
            let sh = wb.sheet(si);
            let mut entry = match old_sheets.iter().position(|c| c.identity == sh.identity) {
                Some(pos) => old_sheets.swap_remove(pos),
                None => SheetBandSearchCache {
                    identity: sh.identity,
                    snapshot: sh.search_snapshot(),
                    scanned_bands: 0,
                    bands: std::collections::BTreeMap::new(),
                },
            };
            let sh_max = sh.used_bounds().map(|(_, _, r2, _)| r2 / BAND_ROWS);
            let cached_max = entry.bands.keys().next_back().copied();
            let max_band = match (sh_max, cached_max) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            let Some(last_band) = max_band else {
                entry.snapshot = sh.search_snapshot();
                entry.scanned_bands = u32::MAX;
                entry.bands.clear();
                next_sheets.push(entry);
                continue;
            };
            let same_ver = sh.cell_version() == entry.snapshot.cell_version();
            if same_ver && entry.scanned_bands > last_band {
                for band_vec in entry.bands.values() {
                    for (r, c, val, form) in band_vec {
                        if hits.len() == HIT_LIMIT {
                            has_more = true;
                            next_sheets.push(entry);
                            break 'sheets;
                        }
                        hits.push(json!({
                            "sheet": sh.name,
                            "cell": cell_name(*r, *c),
                            "value": val,
                            "formula": form,
                        }));
                    }
                }
                next_sheets.push(entry);
                continue;
            }
            let mut stopped_early = false;
            let mut b = 0u32;
            while b <= last_band {
                let band_start = b * BAND_ROWS;
                let band_end = band_start.saturating_add(BAND_ROWS - 1);
                let rect = [(band_start, 0, band_end, u32::MAX)];
                let reuse_band = b < entry.scanned_bands
                    && (same_ver
                        || (sh.same_cells_in(&entry.snapshot, &rect, false)
                            && sh.same_cells_in(&entry.snapshot, &rect, true)));
                if !reuse_band {
                    let mut band_hits = Vec::new();
                    for (cr, cell) in
                        sheetcore::sync::iter_sheet_rect(sh, (band_start, 0, band_end, u32::MAX))
                    {
                        if prepared.matches_cell(cell.as_ref()) {
                            band_hits.push((
                                cr.row,
                                cr.col,
                                cell.value.display(),
                                cell.formula.as_deref().map(|s| format!("={s}")),
                            ));
                            if band_hits.len() > HIT_LIMIT {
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
                        if hits.len() == HIT_LIMIT {
                            has_more = true;
                            stopped_early = true;
                            break;
                        }
                        hits.push(json!({
                            "sheet": sh.name,
                            "cell": cell_name(*r, *c),
                            "value": val,
                            "formula": form,
                        }));
                    }
                }
                b += 1;
                if stopped_early {
                    break;
                }
            }
            if stopped_early {
                if !same_ver {
                    let _ = entry.bands.split_off(&b);
                    entry.scanned_bands = b;
                    entry.snapshot = sh.search_snapshot();
                } else {
                    entry.scanned_bands = entry.scanned_bands.max(b);
                }
                next_sheets.push(entry);
                break 'sheets;
            }
            let _ = entry.bands.split_off(&(last_band.saturating_add(1)));
            entry.scanned_bands = u32::MAX;
            entry.snapshot = sh.search_snapshot();
            next_sheets.push(entry);
        }
        next_sheets.extend(old_sheets);
        *cached_sheets = next_sheets;
        Some(read_hash(&json!({"ok": true, "has_more": has_more, "hits": hits})))
    }

    // Re-run a read against a current calculated view. The complete search result
    // includes absence of matches, and a preview may use dynamic or cross-sheet references.
    fn ai_read_hash_obs(&self, read: &ReadObservation) -> Option<u64> {
        if read.call.name == "inspect_workbook" {
            let index = self.resolve_sheet_index(read.call.arguments["sheet"].as_str())?;
            let rect = read.call.arguments["selection"].as_str().and_then(checked_ai_range)?;
            let calc_pending = self.wb.calc_pending || self.tasks.recalc_pending();
            let date_1904 = self.wb.date_system.is_1904();
            let default_format = self.wb.styles.get(0).format.clone();
            let cur_revs: Vec<_> = self
                .wb
                .sheets
                .iter()
                .map(|s| {
                    (
                        s.identity,
                        s.name.clone(),
                        s.cell_version().clone(),
                        s.display_style_revision(),
                        s.cols.default_size().to_bits(),
                        s.rows.default_size().to_bits(),
                    )
                })
                .collect();
            if let ReadCache::Overview {
                ref wb_path,
                date_1904: prev_1904,
                calc_pending: prev_pending,
                default_format: ref prev_fmt,
                ref sheet_revs,
                hash,
            } = *read.cache.borrow()
                && *wb_path == self.wb.path
                && prev_1904 == date_1904
                && prev_pending == calc_pending
                && *prev_fmt == default_format
                && *sheet_revs == cur_revs
            {
                return Some(hash);
            }
            let overview = build_workbook_context(self, index, rect);
            let h = read_hash(&json!({"ok":true, "overview":overview}));
            *read.cache.borrow_mut() = ReadCache::Overview {
                wb_path: self.wb.path.clone(),
                date_1904,
                calc_pending,
                default_format,
                sheet_revs: cur_revs,
                hash: h,
            };
            return Some(h);
        }
        if read.call.name == "inspect_comments" {
            let (_, result) = self.tool_inspect_comments(&read.call.arguments);
            return Some(read_hash(&result));
        }
        let wb = self.ai_calculated_workbook()?;
        match read.call.name.as_str() {
            "verify_workbook_result" => {
                let si = self.ai_sheet_by_identity(read.sheet?)?;
                verification::compute(wb, &self.wb, si, &read.call.arguments).ok().map(|r| read_hash(&r))
            }
            "profile_columns" => {
                let id = read.sheet?;
                let sh = wb.sheets.iter().find(|sh| sh.identity == id)?;
                let style_rev = sh.display_style_revision();
                let date_1904 = wb.date_system.is_1904();
                let default_format = &wb.styles.get(0).format;
                let mut cache = read.cache.borrow_mut();
                let token = match &*cache {
                    ReadCache::Profile { version, style_rev: old_style, date_1904: old_date, default_format:old_format, token } => {
                        if version == sh.cell_version() && *old_style == style_rev && *old_date == date_1904 && old_format==default_format {
                            return Some(*token);
                        }
                        token.wrapping_add(1)
                    }
                    _ => 0,
                };
                *cache = ReadCache::Profile { version:sh.cell_version().clone(),style_rev,date_1904,default_format:default_format.clone(),token };
                Some(token)
            }
            "search_cells" => self.ai_search_hash_incremental(read, wb),
            "eval_preview" => {
                let f = read
                    .call
                    .arguments
                    .get("formula")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim();
                let view = WorkbookToolView { wb, sheet_idx: self.sheet_idx };
                if let Some(si) = view
                    .resolve_sheet_index(read.call.arguments.get("sheet").and_then(|v| v.as_str()))
                {
                    let sh = wb.sheet(si);
                    let self_contained = eval_preview_is_self_contained(wb, si, f);
                    let date_1904 = wb.date_system.is_1904();
                    let precision_as_displayed = wb.precision_as_displayed;
                    let default_format = wb.styles.get(0).format.as_str();
                    if self_contained
                        && let ReadCache::EvalPreview {
                            sheet_id,
                            ref sheet_ver,
                            styles_rev,
                            date_1904: prev_1904,
                            precision_as_displayed: prev_pad,
                            default_format: ref prev_default_fmt,
                            hash,
                        } = *read.cache.borrow()
                        && sheet_id == sh.identity
                        && sheet_ver == sh.cell_version()
                        && styles_rev == sh.display_style_revision()
                        && prev_1904 == date_1904
                        && prev_pad == precision_as_displayed
                        && prev_default_fmt == default_format
                    {
                        return Some(hash);
                    }
                    let (_, result) = view.tool_eval_preview(&read.call.arguments);
                    let h = read_hash(&result);
                    if self_contained {
                        *read.cache.borrow_mut() = ReadCache::EvalPreview {
                            sheet_id: sh.identity,
                            sheet_ver: sh.cell_version().clone(),
                            styles_rev: sh.display_style_revision(),
                            date_1904,
                            precision_as_displayed,
                            default_format: default_format.to_owned(),
                            hash: h,
                        };
                    } else {
                        *read.cache.borrow_mut() = ReadCache::None;
                    }
                    return Some(h);
                }
                let (_, result) = view.tool_eval_preview(&read.call.arguments);
                Some(read_hash(&result))
            }
            _ => None,
        }
    }

    /// The assistant itself changed the workbook (or it was verified): take a new baseline.
    fn refresh_ai_baseline(&mut self) {
        let Some(turn) = self.ai.active_round.as_ref() else {
            return;
        };
        let revision = (self.doc_gen, self.workspace.wb_epoch);
        let gate = crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb);
        let updated = turn.revision != revision || turn.gate != gate || turn.awaiting_write_results;
        let mut shared_snaps = std::collections::HashMap::new();
        // Never rebase an old Python variable onto a new source value. An
        // intervening tool may itself have changed a cell the REPL captured.
        let mut stale_session = !turn.gate.matches_workbook(self.doc_uid, &self.wb)
            && (!turn.python_reads.is_empty() || turn.python_tabs.is_some());
        let python_hashes: Vec<_> = turn.python_reads.iter().map(|f| {
            if updated || f.hash.is_none() || f.snap.borrow().is_none() {
                let now = self.ai_region_hash_with_snaps(f, Some(&mut shared_snaps));
                stale_session |= f.hash.is_some() && now != f.hash;
                now
            } else {
                f.hash
            }
        }).collect();
        let hashes: Vec<_> = turn
            .footprint
            .iter()
            .map(|f| {
                if updated || f.hash.is_none() {
                    self.ai_region_hash_with_snaps(f, Some(&mut shared_snaps))
                } else {
                    f.hash
                }
            })
            .collect();
        let reads: Vec<_> = turn.reads.iter().map(|read| {
            if updated || read.hash.is_none() {
                self.ai_read_hash_obs(read)
            } else {
                read.hash
            }
        }).collect();
        if let Some(turn) = self.ai.active_round.as_mut() {
            if stale_session {
                turn.execution.business_plan.invalidate();
                turn.python_reset_pending |= turn.sandbox_session.is_some();
                turn.sandbox_session = None;
                turn.python_tabs = None;
                turn.python_reads.clear();
                turn.python_snapshot = None;
            } else {
                for (read, hash) in turn.python_reads.iter_mut().zip(python_hashes) {
                    read.hash = hash;
                }
            }
            for (footprint, hash) in turn.footprint.iter_mut().zip(hashes) {
                footprint.hash = hash;
            }
            for (read, hash) in turn.reads.iter_mut().zip(reads) {
                if read.call.name == "verify_workbook_result" && read.hash.is_some() && read.hash != hash {
                    turn.execution.check_changed(read);
                }
                read.hash = hash;
            }
            turn.retry_check.set(None);
            turn.revision = revision;
            turn.gate = gate;
        }
    }

    /// Why the workbook no longer matches what this turn observed or prepared, if it doesn't.
    fn ai_turn_conflict(&self, turn: &ActiveTurn) -> Option<String> {
        if turn.gate.doc_uid != self.doc_uid || turn.revision.1 != self.workspace.wb_epoch {
            return Some("工作簿在 AI 处理期间已重新载入".into());
        }
        if !turn.gate.matches_workbook(self.doc_uid, &self.wb) {
            return Some("工作簿的行列或工作表结构在 AI 处理期间发生了变化".into());
        }
        if turn.revision.0 == self.doc_gen {
            return None;
        }
        if let Some(tabs) = &turn.python_tabs
            && !self.wb.sheets.iter().map(|sh| (sh.identity, &sh.name))
                .eq(tabs.iter().map(|(id, name)| (*id, name)))
        {
            return Some("Python 读取的工作表列表已变化".into());
        }
        if self.ai_sheet_by_identity(turn.view.sheet).is_none() {
            return Some("提问时的活动工作表在 AI 处理期间被删除".into());
        }
        for read in &turn.reads {
            if self.ai_read_sheet(&read.call) != read.sheet
                || read.hash.is_none()
                || self.ai_read_hash_obs(read) != read.hash
            {
                let what = match read.call.name.as_str() {
                    "search_cells" => "搜索结果",
                    "inspect_workbook" => "工作簿概览",
                    "inspect_comments" => "批注列表",
                    "profile_columns" => "列统计来源",
                    "verify_workbook_result" => "工作簿核对结果",
                    _ => "公式试算结果",
                };
                return Some(format!("{what}在 AI 处理期间发生了变化或有待重算"));
            }
        }
        let changed = turn
            .footprint
            .iter()
            .chain(&turn.python_reads)
            .find(|f| f.hash.is_none() || self.ai_region_hash(f) != f.hash)?;
        let name = self
            .ai_sheet_by_identity(changed.sheet)
            .map(|i| self.wb.sheet(i).name.clone())
            .unwrap_or_default();
        Some(format!(
            "「{name}」{} 在 AI 处理期间发生了变化或有待重算",
            changed.target.label()
        ))
    }

    fn ai_turn_still_valid(&mut self) -> Result<(), String> {
        if let Some(conflict) = self.ai.active_round.as_ref().and_then(|t| self.ai_turn_conflict(t)) {
            return Err(conflict);
        }
        let revision = (self.doc_gen, self.workspace.wb_epoch);
        let gate = crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb);
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.revision = revision;
            turn.gate = gate;
        }
        Ok(())
    }

    fn record_ai_write_batch_results(
        &mut self,
        calls: &[(WireToolCall, Option<u64>)],
        batch_result: JsonValue,
    ) {
        let items = batch_result.as_array().cloned().unwrap_or_default();
        for ((call, _), item) in calls.iter().zip(&items) {
            self.note_ai_footprint(&call.spec, &item["result"]);
        }
        self.refresh_ai_baseline();
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.awaiting_write_results = false;
        }
        for ((call, _), item) in calls.iter().zip(items) {
            let label = item["label"].as_str().unwrap_or("写入单元格").to_string();
            let res = item.get("result").cloned().unwrap_or(JsonValue::Null);
            self.record_ai_tool_observation(&call.spec.name, call.id.clone(), label, res);
        }
    }

    fn record_ai_tool_result(&mut self, call: &WireToolCall, label: String, mut result: JsonValue) {
        let mut displaced_calls = VecDeque::new();
        let mut dependent_calls = VecDeque::new();
        if call.spec.name == "edit_structure" && result["ok"] == true {
            let current = self.ai_view_now();
            if let Some(turn) = self.ai.active_round.as_mut() {
                // Remaining calls were planned against the previous row/column coordinates.
                displaced_calls = std::mem::take(&mut turn.pending_calls);
                turn.invalidate_reads();
                turn.view = current;
            }
            result["coordinates_changed"] = json!(true);
            result["next_step"] = json!("请按新的行列坐标重新读取后续操作区域");
        }
        let initial_search_cache = (call.spec.name == "search_cells")
            .then(|| {
                self.ai
                    .pending_search_cache
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take())
            })
            .flatten()
            .map(|(prepared, sheets)| ReadCache::Search { prepared, sheets });
        self.note_ai_footprint(&call.spec, &result);
        if call.spec.name == "manage_sheet"
            && result["ok"] == true
            && call.spec.arguments["op"].as_str() == Some("rename")
            && let Some(new_name) = result["sheet"].as_str()
        {
            let renamed_id = self
                .resolve_sheet_index(Some(new_name))
                .map(|i| self.wb.sheet(i).identity);
            if let Some(turn) = self.ai.active_round.as_mut() {
                for read in &mut turn.reads {
                    if let Some(rid) = renamed_id
                        && read.sheet == Some(rid)
                        && read.call.arguments.get("sheet").is_some()
                    {
                        read.call.arguments["sheet"] = json!(new_name);
                    }
                    *read.cache.borrow_mut() = ReadCache::None;
                    read.hash = None;
                }
            }
        }
        let moved_view = call.spec.name == "manage_sheet"
            && result["ok"] == true
            && matches!(call.spec.arguments["op"].as_str(), Some("create" | "switch"));
        if moved_view {
            let view = self.ai_view_now();
            if let Some(turn) = self.ai.active_round.as_mut() {
                turn.view = view;
            }
        }
        self.refresh_ai_baseline();
        let sheet = self.ai_read_sheet(&call.spec);
        let profile_cache = if call.spec.name == "profile_columns" && result["ok"] == true {
            self.ai_calculated_workbook().and_then(|wb| {
                wb.sheets
                    .iter()
                    .find(|s| Some(s.identity) == sheet)
                    .map(|s| ReadCache::Profile {
                        version: s.cell_version().clone(),
                        style_rev: s.display_style_revision(),
                        date_1904: wb.date_system.is_1904(),
                        default_format: wb.styles.get(0).format.clone(),
                        token: 0,
                    })
            })
        } else {
            None
        };
        let eval_preview_cache = if call.spec.name == "eval_preview" {
            let f = call
                .spec
                .arguments
                .get("formula")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim();
            self.ai_calculated_workbook().and_then(|wb| {
                let view = WorkbookToolView {
                    wb,
                    sheet_idx: self.sheet_idx,
                };
                let si = view.resolve_sheet_index(
                    call.spec.arguments.get("sheet").and_then(|v| v.as_str()),
                )?;
                if !eval_preview_is_self_contained(wb, si, f) {
                    return None;
                }
                let sh = wb.sheet(si);
                Some(ReadCache::EvalPreview {
                    sheet_id: sh.identity,
                    sheet_ver: sh.cell_version().clone(),
                    styles_rev: sh.display_style_revision(),
                    date_1904: wb.date_system.is_1904(),
                    precision_as_displayed: wb.precision_as_displayed,
                    default_format: wb.styles.get(0).format.clone(),
                    hash: read_hash(&result),
                })
            })
        } else {
            None
        };
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.awaiting_write_results = false;
            if matches!(
                call.spec.name.as_str(),
                "search_cells" | "eval_preview" | "inspect_workbook" | "inspect_comments"
            ) || profile_cache.is_some()
                || (call.spec.name == "verify_workbook_result" && result["ok"] == true)
            {
                let hash = Some(if profile_cache.is_some() { 0 } else { read_hash(&result) });
                let initial_search_cache = profile_cache
                    .or(initial_search_cache)
                    .or(eval_preview_cache);
                if let Some(read) = turn.reads.iter_mut().find(|r| {
                    r.call.name == call.spec.name && r.call.arguments == call.spec.arguments
                }) {
                    read.hash = hash;
                    read.sheet = sheet;
                    if let Some(cache) = initial_search_cache {
                        *read.cache.borrow_mut() = cache;
                    } else if call.spec.name == "eval_preview" {
                        *read.cache.borrow_mut() = ReadCache::None;
                    }
                } else {
                    turn.reads.push(ReadObservation {
                        call: call.spec.clone(),
                        sheet,
                        hash,
                        cache: std::cell::RefCell::new(
                            initial_search_cache.unwrap_or(ReadCache::None),
                        ),
                    });
                }
            }
        }
        let mut label = label;
        let rev = self.ai_calc_revision();
        if let Some(turn) = self.ai.active_round.as_mut() {
            if let Some(mut plan) = turn.plan.take() {
                turn.sandbox_session = None;
                if plan.record(&mut self.ai.schedule_board, &mut result, rev, self.wb.dirty || self.tasks.saving.is_some()) {
                    if let Some(last) = self.ai.messages.last_mut() {
                        if last.tool_logs.len() < 100 || result["ok"] != true { last.tool_logs.push(label); }
                    }
                    turn.plan = Some(plan);
                    return;
                }
                label = format!("连续任务{}（{} / {}）· {label}",
                    if result["ok"] == true {"完成"} else {"暂停"},result["schedule"]["completed"],result["schedule"]["total"]);
            }
            turn.execution.note_result(&call.spec, sheet, &mut label, &mut result);
            if (call.spec.name == "run_python" && turn.execution.recovery.observe(&mut result))
                || matches!(result["error_code"].as_str(), Some("room_rejected" | "room_unconfirmed" | "commit_rejected"))
                || (call.spec.name == "manage_sheet" && result["ok"] == false)
            {
                // Later calls in this response were planned before the failure.
                // Return paired tool observations without executing stale steps.
                dependent_calls = std::mem::take(&mut turn.pending_calls);
            }
            if let Some(batch) = result.get("batch") {
                let progress = self.ai.schedule_board.progress.get_or_insert_with(Default::default);
                progress.unit = "批".into();
                progress.done = batch["completed"].as_u64().unwrap_or(0) as usize;
                progress.total = batch["total"].as_u64().unwrap_or(0) as usize;
                progress.stage = if result["ok"] != true { "待修复" } else if progress.total == progress.done { "核对结果" } else { "执行中" }.into();
                if result["ok"] != true || result["file_check"]["matched"] == false { progress.fail(label.clone()); }
                progress.detail = format!("本批插图 {} 张，导出 {} 个文件",result["stats"]["images_inserted"].as_u64().unwrap_or(0),result["stats"]["files_exported"].as_u64().unwrap_or(0));
            }
        }
        self.record_ai_tool_observation(&call.spec.name, call.id.clone(), label, result);
        for skipped in dependent_calls {
            self.record_ai_observation(skipped.id, "业务步骤失败，等待重新计划".into(),
                json!({"ok":false,"executed":false,"error_code":"business_dependency_failed",
                    "error":"前置业务步骤失败，本调用未执行。修正前置步骤后仅补做遗漏项。"}));
        }
        for skipped in displaced_calls {
            self.record_ai_observation(skipped.id, "行列变更后需重新计划".into(),
                json!({"ok":false,"error":"同批次坐标已失效，请核对新区域后重新调用"}));
        }
    }

    fn record_ai_observation(&mut self, id: String, label: String, result: JsonValue) {
        self.record_ai_tool_observation("", id, label, result);
    }

    fn record_ai_tool_observation(&mut self, tool: &str, id: String, label: String, result: JsonValue) {
        if let Some(last) = self.ai.messages.last_mut() {
            last.tool_logs.push(label);
        }
        let is_err =
            result.get("ok") == Some(&JsonValue::Bool(false)) || result.get("error").is_some();
        if let Some(turn) = self.ai.active_round.as_mut() {
            // Timing belongs in the model's diagnostics, never in the loop
            // fingerprint. Preserve user data named elapsed_ms inside value.
            let mut result = result;
            if result.is_object() && std::mem::take(&mut turn.python_reset_pending) {
                result["session_reset"] = json!(true);
                result["session_hint"] = json!("工作表或已读取的数据已变化，会话已重置。请重新读取来源并初始化变量。");
            }
            let elapsed = result.as_object_mut().and_then(|map| map.remove("elapsed_ms"));
            turn.guard.note_observation(is_err, &result);
            if let Some(ms) = elapsed {
                result["elapsed_ms"] = ms;
            }
            // Keep mutable progress and timings outside semantic loop detection.
            let last = self.ai.messages.last();
            turn.execution.note_observation(tool, &mut result, is_err,
                last.map_or(0, |m| m.exported_files.len()), last.map_or(0, |m| m.undo_ids.len()));
            let mut content = result.to_string();
            if content.len() > OBSERVATION_BYTES {
                // Keep outcome and continuation data structured even when a long
                // file listing or stdout would otherwise push them out of view.
                let mut stub = json!({"truncated":true});
                for key in ["ok", "mutated_workbook", "session_reset", "session_hint",
                    "session_restored", "warnings", "error", "hint", "elapsed_ms",
                    "error_code", "recovery", "batch", "schedule", "timing_ms", "matched", "compared", "business_check", "business_hint", "ledger_check", "combine_check"] {
                    if let Some(value) = result.get(key) {
                        let mut compact = value.clone();
                        if matches!(key, "ledger_check" | "combine_check") && compact.to_string().len() > 1024
                            && let Some(map) = compact.as_object_mut()
                        {
                            map.remove("selectors");
                            map.remove("balances");
                        }
                        if compact.to_string().len() <= 1024 { stub[key] = compact; }
                    }
                }
                if let Some(files) = result.get("exported_files").and_then(JsonValue::as_array) {
                    stub["files_exported"] = json!(files.len());
                }
                if let Some(check) = result.get("file_check") {
                    stub["file_check"] = execution::compact_file_check(check);
                }
                if let Some(page) = result.get("value").filter(|v| v.is_object()) {
                    for key in ["truncated", "next_offset", "warning", "matched", "compared", "status", "reason", "missing_count", "extra_count", "batch_count"] {
                        if let Some(value) = page.get(key)
                            && value.to_string().len() <= 1024
                        {
                            stub["value"][key] = value.clone();
                        }
                    }
                }
                if stub.to_string().len() > OBSERVATION_BYTES - 128 {
                    for key in ["hint","warnings","error","session_hint"] {
                        stub.as_object_mut().unwrap().remove(key);
                    }
                }
                let mut limit = OBSERVATION_BYTES.saturating_sub(stub.to_string().len() + 32);
                loop {
                    let end = content.floor_char_boundary(limit.min(content.len()));
                    stub["preview"] = json!(&content[..end]);
                    let encoded = stub.to_string();
                    if encoded.len() <= OBSERVATION_BYTES || limit == 0 {
                        content = encoded;
                        break;
                    }
                    limit = limit.saturating_sub(encoded.len() - OBSERVATION_BYTES);
                }
            }
            turn.messages
                .push(json!({"role":"tool","tool_call_id":id,"content":content}));
        }
    }

    fn stage_ai_schedule(&mut self, call: &WireToolCall) -> Result<String, String> {
        let spec = schedule::Spec::parse(&call.spec.arguments)?;
        let si = self.python_target_sheet().ok_or("连续任务的目标表已失效")?;
        let sheet = self.wb.sheet(si);
        let target = sheet.name.clone();
        let sheet_id = sheet.identity;
        let recovering = self
            .ai
            .active_round
            .as_ref()
            .is_some_and(|t| t.local_recovery);
        let output = self.effective_ai_output_dir().map(|(p, _)| p);
        self.ai.schedule_board.reload(self.wb.path.as_deref());
        let path = self.wb.path.clone().filter(|_| {
            !self.wb.dirty
                && !self.wb.load_incomplete
                && self.net.is_none()
                && !self.doc.collab.room_lost
                && self.tasks.saving.is_none()
        });
        if !recovering && self.ai.schedule_board.resume.is_some() {
            return Err("当前文件已有未完成计划，请先核对并恢复，或移除原进度".into());
        }
        if self.ai.cfg.api_key.len() >= 8
            && ["code", "summary"].iter().any(|k| {
                call.spec.arguments[*k]
                    .as_str()
                    .is_some_and(|v| v.contains(&self.ai.cfg.api_key))
            })
        {
            return Err("计划含当前模型凭据，已拒绝保存和执行".into());
        }
        let mut label = format!("{} · 默认表「{}」", spec.describe(), target);
        let resume = if recovering {
            let task = self
                .ai
                .schedule_board
                .resume
                .clone()
                .ok_or("没有可恢复的进度")?;
            task.ready(&self.ai.sandbox_mounts, output.as_deref(), self.wb.dirty)?;
            if path.is_none() || task.target() != target || task.args() != call.spec.arguments {
                return Err("请在原本地工作簿的目标工作表恢复".into());
            }
            label.push_str(&task.resume_note());
            Some(task)
        } else {
            None
        };
        label.push_str(if path.is_some() {
            " · 本机加密记录进度，未保存修改需重做"
        } else {
            " · 仅本次会话，未启用跨重启恢复"
        });
        label.push_str(" · ");
        label.push_str(&bounded(
            call.spec.arguments["summary"]
                .as_str()
                .unwrap_or("连续操作")
                .to_owned(),
            600,
        ));
        let plan = schedule::Plan::new(
            call,
            schedule::Location {
                path,
                rev: self.ai_calc_revision(),
                sheet: sheet_id,
                target,
                mounts: self.ai.sandbox_mounts.clone(),
                output,
            },
            resume,
        )?;
        self.ai.schedule_board.progress = Some(plan.progress("等待确认"));
        self.ai.active_round.as_mut().unwrap().plan = Some(plan);
        Ok(label)
    }

    fn advance_ai_schedule(&mut self, ctx: &egui::Context) {
        let Some(turn) = self.ai.active_round.as_mut() else {
            return;
        };
        let Some(plan) = turn.plan.as_mut() else {
            return;
        };
        // Independent slices never inherit globals, modules or shadowed host functions.
        turn.sandbox_session = None;
        turn.python_reads.clear();
        turn.python_tabs = None;
        if plan.pause_requested {
            plan.paused = true;
            plan.pause_requested = false;
            self.ai.schedule_board.progress = Some(plan.progress("已暂停"));
            self.ai.status_hint = "已在批次间暂停，可保存工作簿后继续".into();
            return;
        }
        self.ai.busy = true;
        self.ai.status_hint = "正在核对连续任务来源…".into();
        self.ai.schedule_board.progress = Some(plan.progress("核对来源"));
        plan.begin_check(ctx);
    }

    fn poll_ai_schedule(&mut self, ctx: &egui::Context) -> bool {
        let Some(plan) = self.ai.active_round.as_ref().and_then(|t| t.plan.as_ref()) else {
            return false;
        };
        if !plan.checking() && !plan.running && !plan.paused {
            return false;
        }
        let output = self.effective_ai_output_dir().map(|(p, _)| p);
        let room_pending =
            self.ai.active_round.as_ref().is_some_and(|t| {
                matches!(t.calculation, Some(PendingCalculation::Room { .. }))
            });
        // An already-sent room transaction must first return its authoritative receipt.
        if room_pending {
            return false;
        }
        if !plan.matches(
            &self.ai.sandbox_mounts,
            output.as_deref(),
            self.wb.path.as_deref(),
        ) || self
            .python_target_sheet()
            .map(|si| self.wb.sheet(si).identity)
            != Some(plan.sheet)
            || (plan.path.is_some() && (self.net.is_some() || self.doc.collab.room_lost))
            || self.ai_calc_revision() != plan.rev
        {
            self.fail_ai_round(
                "工作簿、工作表、附件或导出目录已改变，连续任务已停止。".into(),
                false,
            );
            return true;
        }
        if plan.paused {
            return true;
        }
        if plan.path.is_some() && (self.tasks.saving.is_some() || self.ai.schedule_board.saving()) {
            let waiting_prelaunch = plan.waiting_prelaunch_checkpoint();
            self.ai.status_hint = if waiting_prelaunch {
                "正在写入本批任务进度…"
            } else {
                "正在核对已保存批次…"
            }
            .into();
            ctx.request_repaint_after(std::time::Duration::from_millis(if waiting_prelaunch {
                16
            } else {
                60
            }));
            return true;
        }
        if plan.running || self.ai.active_round.as_ref().is_some_and(|turn| turn.calculation.is_some()) {
            return false;
        }
        if plan.path.is_some()
            && let Some(err) = self.ai.schedule_board.take_write_error()
        {
            self.fail_ai_round(format!("无法继续执行：{err}"), false);
            return true;
        }
        if !self.wb.calc_manual && self.ai_calculated_workbook().is_none()
            && let AiToolOutput::Calculating(job) = self.with_calculated_ai_view(
                ctx, Box::new(|_| (String::new(), JsonValue::Null)))
        {
            self.ai.active_round.as_mut().unwrap().calculation = Some(PendingCalculation::Schedule { job });
            self.ai.status_hint = "等待上一批公式重算…".into();
            return true;
        }
        let plan = self
            .ai
            .active_round
            .as_mut()
            .unwrap()
            .plan
            .as_mut()
            .unwrap();
        match plan.poll_check(&mut self.ai.schedule_board) {
            Ok(None) => {
                if plan.waiting_prelaunch_checkpoint() {
                    self.ai.status_hint = "正在写入本批任务进度…".into();
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(80));
                }
            }
            Ok(Some(call)) => {
                self.ai.schedule_board.progress = Some(plan.progress("执行中"));
                self.start_ai_python_sandbox(call, ctx);
            }
            Err(e) => self.fail_ai_round(format!("无法继续执行：{e}"), false),
        }
        true
    }

    pub(super) fn ai_schedule_action(&mut self, action: schedule::Action, ctx: &egui::Context) {
        use schedule::Action;
        match action {
            Action::Pause => {
                if let Some(plan) = self.ai.active_round.as_mut().and_then(|t| t.plan.as_mut()) {
                    plan.pause_requested = true;
                }
            }
            Action::Continue => {
                if let Some(plan) = self.ai.active_round.as_mut().and_then(|t| t.plan.as_mut())
                    && plan.paused
                {
                    if self.tasks.saving.is_some() || self.ai.schedule_board.saving() {
                        self.ai.status_hint = "请等待工作簿保存和进度核对完成".into();
                        return;
                    }
                    if plan.path.is_some()
                        && let Some(err) = self.ai.schedule_board.take_write_error()
                    {
                        self.fail_ai_round(format!("无法继续执行：{err}"), false);
                        return;
                    }
                    plan.resume_after_pause(&self.ai.schedule_board);
                    self.advance_ai_schedule(ctx);
                }
            }
            Action::Discard if !self.ai.busy => {
                self.ai.schedule_board.forget();
                self.ai.schedule_board.progress = None;
            }
            Action::Recover if !self.ai.busy => {
                if !self.finish_pending_edit() {
                    return;
                }
                self.ai.sync_sandbox_mounts_for_doc(self.doc_uid);
                self.ai
                    .schedule_board
                    .reload_with_ctx(self.wb.path.as_deref(), ctx);
                if self.ai.schedule_board.loading() {
                    self.ai.bound_doc_uid = Some(self.doc_uid);
                    self.ai.busy = true;
                    self.ai.status_hint = "正在加载本机任务进度…".into();
                    self.ai.active_round = Some(ActiveTurn {
                        prompt: String::new(),
                        cfg: self.ai.cfg.clone(),
                        messages: Vec::new(),
                        turn_start_idx: 0,
                        folded_rounds: 0,
                        folded_tool_counts: Default::default(),
                        overflow_compactions: 0,
                        guard: TurnGuard::default(),
                        execution: Default::default(),
                        plan: None,
                        local_recovery: true,
                        pending_calls: VecDeque::new(),
                        calculation: Some(PendingCalculation::ScheduleRecover),
                        sandbox_session: None,
                        python_snapshot: None,
                        python_tabs: None,
                        python_reads: Vec::new(),
                        python_reset_pending: false,
                        view: self.ai_view_now(),
                        footprint: Vec::new(),
                        reads: Vec::new(),
                        awaiting_write_results: false,
                        retry_check: Default::default(),
                        revision: (self.doc_gen, self.workspace.wb_epoch),
                        gate: crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb),
                        content_start: 0,
                        reasoning_start: 0,
                    });
                    ctx.request_repaint_after(std::time::Duration::from_millis(16));
                    return;
                }
                self.finish_ai_schedule_recover(ctx);
            }
            _ => {}
        }
    }

    fn finish_ai_schedule_recover(&mut self, ctx: &egui::Context) {
        let Some(task) = self.ai.schedule_board.resume.as_ref() else {
            return;
        };
        let output = self.effective_ai_output_dir().map(|(p, _)| p);
        let ready = task.ready(&self.ai.sandbox_mounts, output.as_deref(), self.wb.dirty);
        if let Err(e) = ready {
            self.ai.schedule_board.notice = e;
            return;
        }
        if self.wb.sheet(self.sheet_idx).name != task.target() {
            self.ai.schedule_board.notice = format!("请先切换到「{}」再恢复", task.target());
            return;
        }
        let args = task.args();
        let prompt = "恢复本机未完成的分批任务".to_owned();
        self.ai.schedule_board.notice.clear();
        if self.ai.bound_doc_uid != Some(self.doc_uid) {
            self.ai.wire_history.clear();
            self.ai.business_rules = None;
        }
        self.ai.bound_doc_uid = Some(self.doc_uid);
        self.ai.calc_base = None;
        self.init_ai_turn(prompt.clone(), prompt, None);
        self.ai.busy = true;
        self.ai.active_round.as_mut().unwrap().local_recovery = true;
        let call = WireToolCall {
            id: "local_resume".into(),
            spec: ToolCallSpec {
                name: "run_python".into(),
                arguments: args,
            },
        };
        self.apply_ai_round(String::new(), None, Ok(vec![call]), ctx);
    }

    fn start_ai_python_sandbox(&mut self, call: WireToolCall, ctx: &egui::Context) {
        self.ai.sync_sandbox_mounts_for_doc(self.doc_uid);
        let batched = call.spec.arguments.get("batch_id").is_some();
        if self.ai.active_round.as_ref().is_some_and(|turn| {
            !turn.execution.accepts_mounts(&self.ai.sandbox_mounts, batched)
        }) {
            let reason = "附件已变化，未执行本次脚本，请重新核对来源";
            self.record_ai_tool_result(&call, reason.into(),
                json!({"ok":false,"error":reason,"error_code":"source_changed","executed":false}));
            self.continue_ai_tools(ctx, false);
            return;
        }
        self.refresh_ai_mount_context();
        let code = call
            .spec
            .arguments
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let summary = call
            .spec
            .arguments
            .get("summary")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("执行 Python 沙箱脚本")
            .to_owned();
        if code.trim().is_empty() {
            self.record_ai_tool_result(
                &call,
                format!("Python 沙箱失败：{summary}"),
                json!({"ok": false, "summary": summary, "error": "run_python 缺少非空 code 参数"}),
            );
            self.continue_ai_tools(ctx, false);
            return;
        }

        let input_mounts = crate::ai_sandbox::mount_specs_from_paths(&self.ai.sandbox_mounts);
        let plan_mode = self.ai.active_round.as_ref().and_then(|t| t.plan.as_ref()).map(|p| p.mode());
        let output_dir = self.effective_ai_output_dir()
            .filter(|_| plan_mode != Some(schedule::Mode::Workbook))
            .map(|(dir, _)| crate::ai_sandbox::OutputDirSpec::new_lazy(dir));
        let Some(target) = self.python_target_sheet() else {
            self.fail_ai_round("提问时的工作表已不存在，已停止 Python 操作。".into(), false);
            return;
        };
        let (request_tx, snapshot_requests) = mpsc::channel::<SnapshotRequest>();
        let (export_tx, exports) = mpsc::channel();
        let wake_snapshot = ctx.clone();
        let bridge = match crate::ai_sandbox::host_ops::WorkbookBridge::deferred(
            target,
            &input_mounts,
            output_dir.clone(),
            move || {
                let (reply, rx) = mpsc::channel();
                request_tx.send(reply).ok()?;
                wake_snapshot.request_repaint();
                rx.recv().ok()
            },
        ) {
            Ok(b) => b,
            Err(err) => {
                self.record_ai_tool_result(
                    &call,
                    format!("Python 沙箱挂载初始化失败：{summary}"),
                    json!({"ok": false, "summary": summary, "error": err.to_string()}),
                );
                self.continue_ai_tools(ctx, false);
                return;
            }
        };

        let expected_revision = self.ai_calc_revision();
        let cancel = crate::ai_sandbox::SandboxCancel::new();
        let worker_cancel = cancel.clone();
        let progress = Arc::new(crate::ai_sandbox::SandboxProgress::new());
        let bridge = bridge
            .with_progress(progress.clone())
            .with_cancel(worker_cancel.clone())
            .with_job_policy(self.ai.active_round.as_ref().map(|t|t.execution.job_policy.for_attempt()).unwrap_or_default())
            .with_export_events(export_tx);
        let mut config = crate::ai_sandbox::SandboxConfig::new(code);
        config.input_mounts = input_mounts;
        config.output_dir = output_dir;
        config.progress = Some(progress.clone());

        let existing_session = self
            .ai
            .active_round
            .as_mut()
            .and_then(|turn| turn.sandbox_session.take());
        let wake = ctx.clone();
        let (tx, rx) = mpsc::channel();

        if let Err(err) = std::thread::Builder::new()
            .name("ai-python-sandbox".into())
            .spawn(move || {
                // Validate/drop any stale warm session on the worker thread so the UI never blocks.
                let reusable = match existing_session {
                    Some(sess) if sess.is_alive() && sess.mounts_match(&config.input_mounts) => {
                        Some(sess)
                    }
                    stale => {
                        drop(stale);
                        None
                    }
                };
                let mut bridge = bridge;
                let started = std::time::Instant::now();
                let (outcome, returned_session) = if worker_cancel.is_cancelled() {
                    drop(reusable);
                    (Err(crate::ai_sandbox::SandboxError::Cancelled), None)
                } else {
                    let active = match reusable {
                        Some(sess) => Ok(sess),
                        None => crate::ai_sandbox::SandboxSession::spawn(
                            config.input_mounts.clone(),
                            config.limits.max_process_memory_bytes,
                        ),
                    };
                    match active {
                        Ok(mut sess) => {
                            let res = sess.exec(&config, &mut bridge, &worker_cancel);
                            let keep = matches!(
                                &res,
                                Ok(_) | Err(crate::ai_sandbox::SandboxError::ScriptError { .. })
                            ) && sess.is_alive()
                                && !worker_cancel.is_cancelled();
                            if keep {
                                sess.enable_background_cleanup();
                                (res, Some(sess))
                            } else {
                                drop(sess);
                                (res, None)
                            }
                        }
                        Err(err) => (Err(err), None),
                    }
                };
                let elapsed_ms = started.elapsed().as_millis() as u64;
                let image_bytes = bridge.image_payload_bytes();
                let proofs = if plan_mode == Some(schedule::Mode::Export) {
                    bridge.exported_files().iter().map(|f| {
                        let path = bridge.output_root().ok_or("缺少导出目录")?.join(&f.relative_path);
                        let hash = checkpoint::fingerprint(&path)?;
                        Ok((path,hash))
                    }).collect()
                } else { Ok(Vec::new()) };
                let report = PythonReport::capture(&bridge);
                let snapshot = bridge.take_read_only_snapshot();
                let outcome = outcome.map(|sbx_res| (sbx_res, bridge.into_patch()));
                let _ = tx.send(SandboxJobResult {
                    elapsed_ms, image_bytes, proofs,
                    report,
                    snapshot,
                    outcome,
                    session: returned_session,
                });
                wake.request_repaint();
            })
        {
            self.record_ai_tool_result(
                &call,
                format!("Python 沙箱启动失败：{summary}"),
                json!({"ok": false, "summary": summary, "error": format!("无法启动沙箱工作线程：{err}")}),
            );
            self.continue_ai_tools(ctx, false);
            return;
        }

        if let Some(index) = self.ai.messages.len().checked_sub(1) {
            self.ai.pending_python_exports.push(PythonExports { index, rx: exports });
        }
        self.ai.status_hint = format_sandbox_progress(&progress.snapshot());
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.calculation = Some(PendingCalculation::PythonSandbox {
                call,
                summary,
                expected_revision,
                job: PendingSandboxJob {
                    snapshot_requests,
                    rx,
                    cancel,
                    progress,
                },
            });
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(120));
    }

    fn wait_ai_room(
        &mut self,
        call: WireToolCall,
        label: String,
        mut result: JsonValue,
        transaction: u64,
        report: Option<PythonReport>,
    ) {
        let Some(turn) = self.ai.active_round.as_mut() else {
            return;
        };
        let fields = result.as_object_mut().unwrap();
        fields.remove("pending_room_tx");
        let sheet = fields.remove("pending_room_sheet").and_then(|v| v.as_u64());
        let edit = if fields.remove("pending_canvas_objects").is_some() {
            let Some(net) = &self.net else {
                self.fail_ai_round("协作会话已结束，无法确认画布对象操作".into(), false);
                return;
            };
            RoomEdit::CanvasObjects {
                doc: self.doc_uid,
                room: net.outbox_session_id(),
                switch_to: sheet,
                rejection: None,
            }
        } else if report.is_none() || fields.remove("pending_sheet_tab").is_some() {
            let Some(net) = &self.net else {
                self.fail_ai_round("协作会话已结束，无法确认工作表操作".into(), false);
                return;
            };
            let switch_to = if report.is_none() && call.spec.arguments["op"] == "create" {
                fields
                    .get("sheet")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
            } else {
                fields
                    .remove("pending_tab_target")
                    .and_then(|v| v.as_str().map(str::to_owned))
            };
            RoomEdit::SheetTab {
                doc: self.doc_uid,
                room: net.outbox_session_id(),
                switch_to,
                rejection: None,
            }
        } else {
            RoomEdit::Image { switch_to: sheet }
        };
        turn.calculation = Some(PendingCalculation::Room {
            report,
            call,
            label,
            result,
            transaction,
            edit,
            stop_after_receipt: false,
        });
        self.ai.status_hint = "正在等待协作主持人确认操作".into();
    }

    // The transport validates the transaction and phase before emitting a
    // rejection. Only one structural request can be outstanding per room.
    pub(crate) fn reject_ai_room_sheet(&mut self, reason: &str) {
        if let Some(PendingCalculation::Room { edit, .. }) = self
            .ai
            .active_round
            .as_mut()
            .and_then(|t| t.calculation.as_mut())
        {
            let (doc, room, rejection) = match edit {
                RoomEdit::SheetTab {
                    doc,
                    room,
                    rejection,
                    ..
                }
                | RoomEdit::CanvasObjects {
                    doc,
                    room,
                    rejection,
                    ..
                } => (doc, room, rejection),
                RoomEdit::Image { .. } => return,
            };
            if *doc == self.doc_uid
                && self
                    .net
                    .as_ref()
                    .is_some_and(|n| n.outbox_session_id() == *room)
            {
                *rejection = Some(reason.to_owned());
            }
        }
    }

    fn poll_ai_sheet_receipt(&self, edit: &RoomEdit, id: u64) -> Option<Result<u64, String>> {
        let net = self.net.as_ref();
        let connection = net.map(|n| n.outbox_session_id());
        let pending = !self.doc.collab.room_lost && !self.doc.collab.in_snapshot
            && net.is_some_and(|n| n.is_live() && n.pending_structure());
        edit.poll_sheet(self.doc_uid, connection.as_deref(), self.undo.room_tx_undo_id(id), pending)
    }

    fn poll_ai_room(&mut self, ctx: &egui::Context, calculation: PendingCalculation) {
        let PendingCalculation::Room {
            report,
            call,
            mut label,
            mut result,
            transaction,
            edit,
            stop_after_receipt,
        } = calculation
        else {
            unreachable!()
        };
        let mut stop_reason = None;
        let response = match &edit {
            RoomEdit::Image { .. } => self.poll_sandbox_image_receipt(transaction),
            RoomEdit::SheetTab { .. } | RoomEdit::CanvasObjects { .. } => {
                self.poll_ai_sheet_receipt(&edit, transaction)
            }
        };
        match response {
            None => {
                self.ai.active_round.as_mut().unwrap().calculation =
                    Some(PendingCalculation::Room {
                        report,
                        call,
                        label,
                        result,
                        transaction,
                        edit,
                        stop_after_receipt,
                    });
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                return;
            }
            Some(Ok(undo_id)) => {
                if let Some(message) = self.ai.messages.last_mut() {
                    message.undo_ids.push(undo_id);
                }
                let switch = match &edit {
                    RoomEdit::Image { switch_to } | RoomEdit::CanvasObjects { switch_to, .. } => {
                        switch_to.map(|id| self.ai_sheet_by_identity(id))
                    }
                    RoomEdit::SheetTab { switch_to, .. } => switch_to
                        .as_ref()
                        .map(|name| self.wb.sheets.iter().position(|s| s.name == *name)),
                };
                if let Some(target) = switch {
                    if !target.is_some_and(|si| {
                        !self.wb.sheet(si).is_hidden()
                            && self.editing.is_none()
                            && self.editor.dv_alert.is_none()
                            && self.switch_sheet_view(si)
                    }) {
                        let reason = "协作操作已提交，但无法切换目标工作表。已保留当前输入并停止后续操作，可撤销本轮修改。";
                        result["warning"] = json!(reason);
                        stop_reason = Some(reason);
                    }
                    result["active_sheet"] = json!(self.wb.sheet(self.sheet_idx).name);
                } else if report.is_some()
                    && let Some(si) = self.python_target_sheet()
                {
                    result["active_sheet"] = json!(self.wb.sheet(si).name);
                }
                self.ai.calc_base = None;
                let view = self.ai_view_now();
                if let Some(turn) = self.ai.active_round.as_mut() {
                    turn.python_snapshot = None;
                    if switch.is_some() {
                        turn.view = view;
                    }
                    if matches!(edit, RoomEdit::SheetTab { .. }) && report.is_some() {
                        turn.invalidate_reads();
                    }
                }
                result["ok"] = json!(true);
                result["mutated_workbook"] = json!(true);
            }
            Some(Err(reason)) => {
                let unconfirmed = matches!(
                    edit,
                    RoomEdit::SheetTab {
                        rejection: None,
                        ..
                    } | RoomEdit::CanvasObjects {
                        rejection: None,
                        ..
                    }
                );
                let code = if unconfirmed {
                    "room_unconfirmed"
                } else {
                    "room_rejected"
                };
                // Discard speculative sheets, script output and counters. The report
                // independently restores evidence of files already exported.
                result = json!({"ok":false, "error":reason, "error_code":code, "mutated_workbook":false});
                if report.is_some() {
                    let session = self
                        .ai
                        .active_round
                        .as_mut()
                        .and_then(|t| t.sandbox_session.as_mut());
                    result["session_restored"] = json!(session.is_some());
                    if let Some(session) = session {
                        session.reject_last_exec();
                    }
                }
                label = format!("协作操作未确认：{reason}");
                if unconfirmed {
                    stop_reason = Some("未收到匹配的协作回执，已停止后续操作，请先核对工作簿。");
                }
            }
        }
        if let Some(report) = report {
            report.annotate(&mut self.ai, &self.wb, &mut label, &mut result);
        }
        let ambiguous = self.ai.active_round.as_ref().is_some_and(|t| {
            t.plan.as_ref().is_some_and(|p| {
                result["ok"] == true
                    && (p.rev.1.wrapping_add(1) != self.doc_gen
                        || !t.gate.matches_workbook(self.doc_uid, &self.wb))
            })
        });
        self.record_ai_tool_result(&call, label, result);
        if let Some(reason) = stop_reason {
            self.stop_ai_generation();
            self.ai.status_hint = reason.into();
        } else if ambiguous {
            self.fail_ai_round(
                "已保留协作回执，期间另有工作簿变更，已停止后续批次。".into(),
                false,
            );
        } else if stop_after_receipt {
            self.stop_ai_generation();
            self.ai.status_hint = "已核对本次协作回执，已停止生成".into();
        } else {
            self.continue_ai_tools(ctx, false);
        }
    }

    pub(super) fn commit_ai_python_patch(
        &mut self,
        summary: &str,
        sbx_res: crate::ai_sandbox::SandboxResult,
        patch: crate::ai_sandbox::host_ops::StagedWorkbookPatch,
        record_undo_ids: bool,
    ) -> (String, JsonValue) {
        let summary_lines = patch.summary_lines();
        let switched = patch.requested_sheet_switch();
        let target = self.python_target_sheet();
        let started = std::time::Instant::now();
        let committed = patch.commit_to_app(self);
        if let Some(turn) = self.ai.active_round.as_mut() {
            turn.execution.time.commit += started.elapsed();
        }
        match committed {
            Ok(receipt) => {
                if record_undo_ids
                    && !receipt.undo_ids.is_empty()
                    && let Some(last) = self.ai.messages.last_mut()
                {
                    last.undo_ids.extend(receipt.undo_ids.iter().copied());
                }
                self.ai.record_python_exports(receipt.output_root.as_deref(), &receipt.exported_files);
                let active_sheet = if switched {
                    receipt.active_sheet.clone()
                } else {
                    target.and_then(|i| self.wb.sheets.get(i)).map(|s| s.name.clone())
                        .unwrap_or_else(|| receipt.active_sheet.clone())
                };
                if receipt.pending_room_tx.is_none() && (receipt.mutated_workbook || switched) {
                    self.ai.calc_base = None;
                    let current_view = self.ai_view_now();
                    if let Some(turn) = self.ai.active_round.as_mut() {
                        if switched {
                            turn.view = current_view;
                        }
                        turn.python_snapshot = None;
                        if !receipt.created_sheets.is_empty()
                            || !receipt.renamed_sheets.is_empty()
                            || (self.wb.calc_manual && self.wb.calc_pending)
                        {
                            turn.invalidate_reads();
                        }
                    }
                }
                let exported: Vec<JsonValue> = receipt
                    .exported_files
                    .iter()
                    .map(|f| {
                        json!({
                            "virtual_path": f.virtual_path,
                            "relative_path": f.relative_path,
                            "bytes_written": f.bytes_written,
                        })
                    })
                    .collect();
                let detail = if summary_lines.is_empty() {
                    String::new()
                } else {
                    format!("（{}）", summary_lines.join("，"))
                };
                let label = format!("Python 沙箱：{summary}{detail}");
                let mut result = json!({
                    "ok": true,
                    "summary": summary,
                    "value": sbx_res.value,
                    "stdout": sbx_res.stdout,
                    "elapsed_ms": sbx_res.stats.elapsed_ms,
                    "mutated_workbook": receipt.mutated_workbook,
                    "active_sheet": active_sheet,
                    "created_sheets": receipt.created_sheets,
                    "renamed_sheets": receipt.renamed_sheets,
                    "exported_files": exported,
                    "stats": {
                        "cells_written": receipt.stats.cells_written,
                        "images_inserted": receipt.stats.images_inserted,
                        "row_heights_set": receipt.stats.row_heights_set,
                        "col_widths_set": receipt.stats.col_widths_set,
                        "sheets_created": receipt.stats.sheets_created,
                        "sheets_renamed": receipt.stats.sheets_renamed,
                        "files_exported": receipt.stats.files_exported,
                        "host_calls": receipt.stats.host_calls,
                    },
                });
                if let Some(id) = receipt.pending_room_tx {
                    result.as_object_mut().unwrap().remove("ok");
                    if receipt.pending_canvas_objects {
                        result["pending_canvas_objects"] = json!(true);
                    } else if !receipt.created_sheets.is_empty() || !receipt.renamed_sheets.is_empty() {
                        result["pending_sheet_tab"] = json!(true);
                        if switched {
                            result["pending_tab_target"] = json!(receipt.active_sheet);
                        }
                    }
                    result["pending_room_tx"] = json!(id);
                    result["pending_room_sheet"] = json!(receipt.pending_room_sheet);
                }
                (label, result)
            }
            Err(err) => (
                format!("Python 沙箱提交被拒绝：{summary}"),
                json!({
                    "ok": false,
                    "summary": summary,
                    "error": err,
                    "error_code": "commit_rejected",
                    "stdout": sbx_res.stdout,
                }),
            ),
        }
    }

    fn next_ai_round(&mut self) {
        self.ai.round += 1;
        self.ai.status_hint = format!("第 {} 轮推理中…", self.ai.round);
        self.launch_ai_round();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    pub(super) fn run(app: &mut SheetApp, ctx: &egui::Context, id: &str, code: &str) {
        app.finish_ai_round(String::new(), None, Ok(vec![call(id, "run_python",
            json!({"summary": "Python 回归", "code": code}))]), ctx);
        finish_calculations(app, ctx);
        if let Some(cancel) = app.ai.cancel.take() { cancel.cancel(); }
        app.ai.rx = None;
    }

    pub(super) fn pending_app(ctx: &egui::Context) -> SheetApp {
        let mut app = SheetApp::new_with_context(ctx, None);
        // Exercise the user-selectable automatic blank-entry path in the low-level turn tests.
        app.ai.cfg.confirm_blank_writes = false;
        // Follow-up rounds launched by these tests must stay on this machine.
        app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.busy = true;
        app.ai.round = 1;
        app.ai.active_round = Some(ActiveTurn {
            prompt: "读取选区".into(),
            cfg: app.ai.cfg.clone(),
            messages: Vec::new(),
            turn_start_idx: 0,
            folded_rounds: 0,
            folded_tool_counts: std::collections::BTreeMap::new(),
            overflow_compactions: 0,
            guard: TurnGuard::default(),
            execution: Default::default(),
            plan: None,
            local_recovery: false,
            pending_calls: VecDeque::new(),
            calculation: None,
            sandbox_session: None,
            python_snapshot: None,
            python_tabs: None,
            python_reads: Vec::new(),
            python_reset_pending: false,
            view: app.ai_view_now(),
            footprint: Vec::new(),
            reads: Vec::new(),
            awaiting_write_results: false,
            retry_check: Default::default(),
            revision: (app.doc_gen, app.workspace.wb_epoch),
            gate: crate::bg_gate::CoordGate::workbook(app.doc_uid, &app.wb),
            content_start: 0,
            reasoning_start: 0,
        });
        app
    }

    pub(super) fn call(id: &str, name: &str, arguments: JsonValue) -> WireToolCall {
        WireToolCall {
            id: id.into(),
            spec: ToolCallSpec {
                name: name.into(),
                arguments,
            },
        }
    }

    pub(super) fn number(n: f64) -> Cell {
        Cell {
            value: Value::Number(n),
            formula: None,
        }
    }

    pub(super) fn finish_calculations(app: &mut SheetApp, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.ai.active_round.as_ref().is_some_and(|turn| turn.calculation.is_some()) {
            assert!(Instant::now() < deadline, "{}", app.ai.status_hint);
            app.poll_ai(ctx);
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn ai_initial_messages_only_include_trusted_coordinates_until_workbook_tool_is_called() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.wb.sheet_mut(0).name = "客户名单样本".into();
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("单元格样本".into()),
                formula: None,
            },
        );
        let messages = app.ai_prompt_messages("分析当前工作簿");
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert!(
            messages[0]["content"]
                .as_str()
                .unwrap()
                .contains(&format!("1/{}", app.wb.sheets.len()))
        );
        assert_eq!(
            messages[1],
            json!({"role":"user","content":"分析当前工作簿"})
        );
        let system = messages[0]["content"].as_str().unwrap();
        assert!(!system.contains("客户名单样本") && !system.contains("单元格样本"));
        let overview = ToolCallSpec {
            name: "inspect_workbook".into(),
            arguments: json!({}),
        };
        let AiToolOutput::Ready(_, result) = app.execute_ai_tool(&overview, &ctx) else {
            panic!("overview must be immediate")
        };
        assert!(
            result["overview"]
                .as_str()
                .unwrap()
                .contains("客户名单样本")
        );
    }

    #[test]
    fn ai_tool_round_echoes_server_reasoning_only_in_active_conversation() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.wb.calc_pending = true;
        app.finish_ai_round(
            String::new(),
            Some("工具推理标记".into()),
            Ok(vec![call("read", "inspect_sheet", json!({}))]),
            &ctx,
        );
        let turn = app.ai.active_round.as_ref().unwrap();
        let assistant = turn.messages.last().unwrap();
        assert_eq!(assistant["reasoning_content"], "工具推理标记");
        assert_eq!(assistant["tool_calls"][0]["id"], "read");
        app.finish_ai_round("已读取".into(), None, Ok(vec![]), &ctx);
        let next = app.ai_prompt_messages("下一条");
        assert!(next.iter().all(
            |m| m.get("reasoning_content").is_none() && !m.to_string().contains("工具推理标记")
        ));
    }

    #[test]
    fn ai_worker_disconnect_ends_busy_state_and_preserves_partial_reply() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        let (tx, rx) = mpsc::channel();
        app.ai.rx = Some(rx);
        tx.send(StreamMsg::ContentDelta("部分回答".into())).unwrap();
        drop(tx);
        app.poll_ai(&ctx);
        assert!(!app.ai.busy);
        assert_eq!(app.ai.messages.last().unwrap().content, "部分回答");
        assert!(app.can_retry_ai_round());
        assert!(app.ai.wire_history.is_empty());
    }

    #[test]
    fn ai_tools_ignore_selection_and_unrelated_edits_but_not_changes_to_observed_cells() {
        for observed_cell_changed in [false, true] {
            let ctx = egui::Context::default();
            let mut app = pending_app(&ctx);
            app.wb.sheet_mut(0).set(0, 0, number(1.0));
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call("read", "inspect_sheet", json!({"range":"A1"}))]),
                &ctx,
            );
            assert_eq!(app.ai.messages.last().unwrap().tool_logs.len(), 1);
            // While the model works, the user clicks elsewhere and a collaborator edits another cell.
            app.sel = (5, 5);
            app.sel_end = app.sel;
            app.wb.sheet_mut(0).set(9, 9, number(7.0));
            app.doc_gen += 1;
            if observed_cell_changed {
                app.wb.sheet_mut(0).set(0, 0, number(2.0));
                app.doc_gen += 1;
            }
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call("write", "set_cells", json!({"edits":[{"cell":"B1","value":3}]}))]),
                &ctx,
            );
            let last = app.ai.messages.last().unwrap();
            if observed_cell_changed {
                assert!(!app.ai.busy);
                assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
                assert_eq!(last.tool_logs.len(), 1);
                let error = last.error.as_deref().unwrap();
                assert!(error.contains("A1") && error.contains("变化"), "{error}");
            } else {
                assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(3.0));
                assert_eq!(last.tool_logs.len(), 2);
            }
            app.stop_ai_generation();
        }
    }

    #[test]
    fn ai_confirmation_rejects_reuse_of_the_displayed_sheet_name() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        let original = app.wb.sheet(0).name.clone();
        app.add_sheet();
        app.refresh_ai_baseline();
        let other = app.sheet_idx;
        app.wb.sheet_mut(0).set(0, 0, number(10.0));
        app.wb.sheet_mut(other).set(0, 0, number(80.0));
        app.finish_ai_round(String::new(), None, Ok(vec![call("clear", "data_operation",
            json!({"op":"clear_contents", "sheet":original, "range":"A1"}),
        )]), &ctx);
        assert!(app.ai.confirmation_label.is_some());
        assert!(app.set_sheet_name(0, "Archive"));
        assert!(app.set_sheet_name(other, &original));
        app.answer_ai_confirmation(true, &ctx);
        assert!(app.ai.messages.last().unwrap().error.is_some());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0));
        assert_eq!(app.wb.sheet(other).value(0, 0), Value::Number(80.0));
    }

    #[test]
    fn ai_inspection_rechecks_calculated_and_formatted_results() {
        for change_format in [false, true] {
            let ctx = egui::Context::default();
            let mut app = pending_app(&ctx);
            app.wb.sheet_mut(0).set(0, 0, number(10.0));
            app.wb.sheet_mut(0).set(0, 1, Cell {
                formula: Some("A1*2".into()), value: Value::Number(20.0),
            });
            app.finish_ai_round(String::new(), None, Ok(vec![call("read", "inspect_sheet",
                json!({"range":"B1"}),
            )]), &ctx);
            if change_format {
                let mut style = app.wb.styles.get(0).clone();
                style.format = "0.00%".into();
                let index = app.wb.styles.intern(style);
                app.wb.sheet_mut(0).set_style(0, 1, index);
            } else {
                app.wb.sheet_mut(0).set(0, 0, number(30.0));
                sheetcore::formula::recalc_all(&mut app.wb);
                assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(60.0));
            }
            app.doc_gen += 1;
            app.finish_ai_round(String::new(), None, Ok(vec![call("write", "set_cells",
                json!({"edits":[{"cell":"C1","value":20}]}),
            )]), &ctx);
            assert!(app.ai.status_hint.contains("B1"), "{}", app.ai.status_hint);
            assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
        }
    }

    #[test]
    fn ai_search_detects_new_matches_and_accepts_unrelated_edits() {
        for (initial_hit, matching_edit) in [(false, false), (false, true), (true, true)] {
            let ctx = egui::Context::default();
            let mut app = pending_app(&ctx);
            let invoice = Cell { value: Value::Text("Invoice 17".into()), formula: None };
            if initial_hit {
                app.wb.sheet_mut(0).set(0, 0, invoice.clone());
            }
            app.finish_ai_round(String::new(), None, Ok(vec![call("search", "search_cells",
                json!({"query":"invoice 17"}),
            )]), &ctx);
            finish_calculations(&mut app, &ctx);
            app.wb.sheet_mut(0).set(300, 0, if matching_edit { invoice } else { number(3.0) });
            app.doc_gen += 1;
            app.finish_ai_round(String::new(), None, Ok(vec![call("write", "set_cells",
                json!({"edits":[{"cell":"C1","value":1}]}),
            )]), &ctx);
            assert_eq!(app.wb.sheet(0).value(0, 2),
                if matching_edit { Value::Empty } else { Value::Number(1.0) });
            assert_eq!(app.ai.messages.last().unwrap().error.is_some(), matching_edit);
            app.stop_ai_generation();
        }
    }

    #[test]
    fn ai_preview_rechecks_its_result_before_editing() {
        for (column, conflict) in [(0, true), (1, false)] {
            let ctx = egui::Context::default();
            let mut app = pending_app(&ctx);
            app.wb.sheet_mut(0).set(0, 0, number(4.0));
            app.finish_ai_round(String::new(), None, Ok(vec![call("preview", "eval_preview",
                json!({"formula":"=A1*2"}),
            )]), &ctx);
            finish_calculations(&mut app, &ctx);
            app.wb.sheet_mut(0).set(0, column, number(10.0));
            app.doc_gen += 1;
            app.finish_ai_round(String::new(), None, Ok(vec![call("write", "set_cells",
                json!({"edits":[{"cell":"C1","value":8}]}),
            )]), &ctx);
            assert_eq!(app.wb.sheet(0).value(0, 2),
                if conflict { Value::Empty } else { Value::Number(8.0) });
            assert_eq!(app.ai.messages.last().unwrap().error.is_some(), conflict);
            app.stop_ai_generation();
        }
    }

    #[test]
    fn ai_revalidates_manual_values_before_finishing_confirming_or_retrying() {
        for action in ["finish", "confirm", "retry"] {
            for related_edit in [false, true] {
                let ctx = egui::Context::default();
                let mut app = pending_app(&ctx);
                app.wb.sheet_mut(0).set(0, 0, number(4.0));
                app.wb.sheet_mut(0).set(0, 1, Cell {
                    formula: Some("A1*2".into()), value: Value::Empty,
                });
                app.wb.sheet_mut(0).set(0, 2, number(1.0));
                app.wb.calc_manual = true;
                app.wb.calc_pending = true;
                app.finish_ai_round(String::new(), None, Ok(vec![
                    call("read", "inspect_sheet", json!({"range":"B1"})),
                    call("search", "search_cells", json!({"query":"8"})),
                ]), &ctx);
                finish_calculations(&mut app, &ctx);
                assert_eq!(app.ai.messages.last().unwrap().tool_logs.len(), 2);
                if action == "confirm" {
                    app.finish_ai_round(String::new(), None, Ok(vec![call("write", "set_cells",
                        json!({"edits":[{"cell":"C1","value":8}]}),
                    )]), &ctx);
                    assert!(app.ai.confirmation_label.is_some());
                } else if action == "retry" {
                    app.fail_ai_round("本地测试中断".into(), true);
                }
                app.wb.sheet_mut(0).set(if related_edit { 0 } else { 5 }, 0, number(20.0));
                app.doc_gen += 1;
                match action {
                    "confirm" => app.answer_ai_confirmation(true, &ctx),
                    "retry" => {
                        assert!(app.can_retry_ai_round());
                        app.retry_failed_ai_round();
                    }
                    _ => app.finish_ai_round("结果为 8".into(), None, Ok(vec![]), &ctx),
                }
                assert!(matches!(app.ai.active_round.as_ref().unwrap().calculation,
                    Some(PendingCalculation::Validate { .. })));
                finish_calculations(&mut app, &ctx);
                let last = app.ai.messages.last().unwrap();
                assert_eq!(last.error.is_some(), related_edit, "{action}: {}", app.ai.status_hint);
                assert_eq!(app.wb.sheet(0).value(0, 2),
                    Value::Number(if action == "confirm" && !related_edit { 8.0 } else { 1.0 }));
                assert_eq!(last.undo_ids.len(), usize::from(action == "confirm" && !related_edit));
                if action == "finish" && !related_edit {
                    assert_eq!(app.ai.status_hint, "已完成");
                }
                app.stop_ai_generation();
            }
        }
    }

    #[test]
    fn ai_scoped_reads_keep_the_sheet_identity_even_when_the_result_is_unchanged() {
        for tool in ["search_cells", "eval_preview"] {
            let ctx = egui::Context::default();
            let mut app = pending_app(&ctx);
            app.add_sheet();
            let target = app.sheet_idx;
            let name = app.wb.sheet(target).name.clone();
            app.add_sheet();
            app.refresh_ai_baseline();
            let replacement = app.sheet_idx;
            let args = json!({"sheet":name, "query":"unmatched invoice", "formula":"=1"});
            app.finish_ai_round(String::new(), None, Ok(vec![call("read", tool, args)]), &ctx);
            finish_calculations(&mut app, &ctx);
            assert!(app.set_sheet_name(target, "Archive"));
            assert!(app.set_sheet_name(replacement, &name));
            app.finish_ai_round(String::new(), None, Ok(vec![call("write", "set_cells",
                json!({"sheet":name, "edits":[{"cell":"A1","value":1}]}),
            )]), &ctx);
            assert!(app.ai.messages.last().unwrap().error.is_some());
            assert_eq!(app.wb.sheet(replacement).value(0, 0), Value::Empty);
        }
    }

    #[test]
    fn ai_first_pending_read_rejects_name_reuse_and_accepts_sheet_moves() {
        for (tool, reuse_name) in [("inspect_sheet", true), ("eval_preview", true), ("inspect_sheet", false)] {
            let ctx = egui::Context::default();
            let mut app = pending_app(&ctx);
            app.add_sheet();
            app.refresh_ai_baseline();
            let other = app.sheet_idx;
            let original = app.wb.sheet(0).name.clone();
            app.wb.sheet_mut(0).set(0, 0, number(4.0));
            app.wb.sheet_mut(other).set(0, 0, number(90.0));
            app.wb.calc_manual = true;
            app.wb.calc_pending = true;
            app.finish_ai_round(String::new(), None, Ok(vec![call("read", tool,
                json!({"sheet":original, "range":"A1", "formula":"=A1"}),
            )]), &ctx);
            assert!(app.ai.active_round.as_ref().unwrap().calculation.is_some());
            if reuse_name {
                assert!(app.set_sheet_name(0, "Archive"));
                assert!(app.set_sheet_name(other, &original));
            } else {
                app.move_sheet(0, 1);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while app.ai.active_round.as_ref().is_some_and(|t| t.calculation.is_some()) {
                assert!(Instant::now() < deadline);
                app.poll_ai(&ctx);
                std::thread::sleep(Duration::from_millis(2));
            }
            if reuse_name {
                assert!(app.ai.status_hint.contains("工作表已变化"), "{}", app.ai.status_hint);
                assert!(app.ai.messages.last().unwrap().tool_logs.is_empty());
            } else {
                let turn = app.ai.active_round.as_ref().unwrap();
                let result = turn.messages.iter().find(|m| m["role"] == "tool").unwrap();
                let observation: JsonValue = serde_json::from_str(result["content"].as_str().unwrap()).unwrap();
                assert_eq!(observation["cells"][0]["value"], "4");
                app.stop_ai_generation();
            }
        }
    }

    #[test]
    fn ai_overview_keeps_its_view_and_rechecks_other_sheets_used_ranges() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.add_sheet();
        app.refresh_ai_baseline();
        let other = app.sheet_idx;
        let observed = app.wb.sheet(0).name.clone();
        app.sheet_idx = 0;
        app.finish_ai_round(String::new(), None, Ok(vec![call("read", "inspect_workbook",
            json!({"sheet":observed}),
        )]), &ctx);
        app.sheet_idx = other;
        app.sel = (40, 50);
        app.sel_end = app.sel;
        app.doc_gen += 1;
        assert!(app.ai_turn_still_valid().is_ok());
        app.wb.sheet_mut(other).set(200, 20, number(4.0));
        app.doc_gen += 1;
        app.finish_ai_round(String::new(), None, Ok(vec![call("write", "set_cells",
            json!({"sheet":observed, "edits":[{"cell":"C1","value":1}]}),
        )]), &ctx);
        assert!(app.ai.status_hint.contains("概览"), "{}", app.ai.status_hint);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
    }

    #[test]
    fn ai_search_rechecks_whether_the_first_thirty_matches_were_exhaustive() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        for row in 0..30 {
            app.wb.sheet_mut(0).set(row, 0, number(17.0));
        }
        app.finish_ai_round(String::new(), None, Ok(vec![call("search", "search_cells",
            json!({"query":"17"}),
        )]), &ctx);
        finish_calculations(&mut app, &ctx);
        app.wb.sheet_mut(0).set(30, 0, number(17.0));
        app.doc_gen += 1;
        app.finish_ai_round(String::new(), None, Ok(vec![call("write", "set_cells",
            json!({"edits":[{"cell":"C1","value":30}]}),
        )]), &ctx);
        assert!(app.ai.status_hint.contains("搜索"), "{}", app.ai.status_hint);
        assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
    }

    #[test]
    fn ai_omitted_targets_follow_the_view_given_to_the_model() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.sel = (2, 1);
        app.sel_end = (3, 2);
        let view = app.ai_view_now();
        let original = app.wb.sheet(0).name.clone();
        assert!(sheetcore::sheet_ops::insert_sheet(
            &mut app.wb,
            1,
            sheetcore::model::Sheet::new("Other")
        ));
        app.sheet_idx = 1;
        app.sel = (9, 9);
        app.sel_end = (9, 9);

        let mut clear = ToolCallSpec {
            name: "data_operation".into(),
            arguments: json!({"op":"clear_contents"}),
        };
        app.pin_ai_call(view, &mut clear).unwrap();
        assert_eq!(clear.arguments["sheet"], original.as_str());
        let range = clear.arguments["range"].as_str().unwrap();
        assert_eq!(checked_ai_range(range), Some((2, 1, 3, 2)));

        let mut overview = ToolCallSpec {
            name: "inspect_workbook".into(),
            arguments: json!({}),
        };
        app.pin_ai_call(view, &mut overview).unwrap();
        let AiToolOutput::Ready(_, result) = app.execute_ai_tool(&overview, &ctx) else {
            panic!("overview must be immediate")
        };
        let text = result["overview"].as_str().unwrap();
        assert!(text.contains(&format!("当前活动工作表：{original}，当前选区：")), "{text}");

        let mut invalid = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"sheet": 3, "edits": []}),
        };
        assert!(app.pin_ai_call(view, &mut invalid).is_err());
    }

    #[test]
    fn ai_unbounded_rounds_execute_beyond_64_without_arbitrary_cap() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.ai.round = 64;
        app.finish_ai_round(
            "继续执行第 65 轮读取".into(),
            None,
            Ok(vec![call("read_65", "inspect_sheet", json!({"range":"A1"}))]),
            &ctx,
        );
        assert!(app.ai.busy, "round 64 must no longer hit a fixed cap");
        assert_eq!(app.ai.round, 65);
        assert_eq!(app.ai.messages.last().unwrap().tool_logs.len(), 1);
        assert!(app.ai.messages.last().unwrap().error.is_none());
        app.stop_ai_generation();
    }

    #[test]
    fn ai_turn_guard_nudges_and_breaks_exact_ping_pong_and_error_loops() {
        // 1. Consecutive parse failures trip cleanly at MAX_CONSECUTIVE_PARSE_ERRORS.
        let mut g = TurnGuard::default();
        for _ in 0..(MAX_CONSECUTIVE_PARSE_ERRORS - 1) {
            assert!(g.note_parse_error().is_ok());
        }
        assert!(g.note_parse_error().is_err());

        // 2. Exact no-progress repeat: 4th repeat nudges; obeying with novel write resets;
        //    ignoring nudge for 2 more repeats breaks.
        let mut g = TurnGuard::default();
        let read_a = [call("c1", "inspect_sheet", json!({"range": "A1"}))];
        for i in 0..3 {
            g.begin_batch(&read_a, 10);
            g.note_observation(false, r#"{"ok":true,"v":1}"#);
            assert_eq!(g.finish_batch(10), LoopVerdict::Continue, "round {i}");
        }
        g.begin_batch(&read_a, 10);
        g.note_observation(false, r#"{"ok":true,"v":1}"#);
        assert!(matches!(g.finish_batch(10), LoopVerdict::Nudge(_)));

        // Obey nudge with a real mutation -> clears loop state cleanly.
        let write_b = [call("c2", "set_cells", json!({"edits":[{"cell":"A1","value":42}]}))];
        g.begin_batch(&write_b, 10);
        g.note_observation(false, r#"{"ok":true}"#);
        assert_eq!(g.finish_batch(11), LoopVerdict::Continue);
        assert!(!g.loop_nudged);

        // Repeat again after reset, then ignore nudge -> trips Break.
        for _ in 0..3 {
            g.begin_batch(&read_a, 11);
            g.note_observation(false, r#"{"ok":true,"v":42}"#);
            assert_eq!(g.finish_batch(11), LoopVerdict::Continue);
        }
        g.begin_batch(&read_a, 11);
        g.note_observation(false, r#"{"ok":true,"v":42}"#);
        assert!(matches!(g.finish_batch(11), LoopVerdict::Nudge(_)));
        g.begin_batch(&read_a, 11);
        g.note_observation(false, r#"{"ok":true,"v":42}"#);
        assert_eq!(g.finish_batch(11), LoopVerdict::Continue);
        g.begin_batch(&read_a, 11);
        g.note_observation(false, r#"{"ok":true,"v":42}"#);
        assert!(matches!(g.finish_batch(11), LoopVerdict::Break(_)));

        // 3. Period-2 ping-pong loop (A -> B -> A -> B -> A -> B) without mutation nudges then breaks.
        let mut g = TurnGuard::default();
        let read_b = [call("c3", "inspect_workbook", json!({}))];
        for i in 0..5 {
            let batch = if i % 2 == 0 { &read_a } else { &read_b };
            g.begin_batch(batch, 1);
            g.note_observation(false, if i % 2 == 0 { "obsA" } else { "obsB" });
            assert_eq!(g.finish_batch(1), LoopVerdict::Continue);
        }
        g.begin_batch(&read_b, 1);
        g.note_observation(false, "obsB");
        assert!(matches!(g.finish_batch(1), LoopVerdict::Nudge(_)));
        g.begin_batch(&read_a, 1);
        g.note_observation(false, "obsA");
        assert_eq!(g.finish_batch(1), LoopVerdict::Continue);
        g.begin_batch(&read_b, 1);
        g.note_observation(false, "obsB");
        assert!(matches!(g.finish_batch(1), LoopVerdict::Break(_)));

        // 4. Consecutive all-failed tool rounds nudge at 3 and break at 6.
        let mut g = TurnGuard::default();
        for i in 1..=6 {
            let bad = [call("e", "set_cells", json!({"edits":[{"cell": format!("Z{i}"), "value": i}]}))];
            g.begin_batch(&bad, 1);
            g.note_observation(true, r#"{"ok":false,"error":"protected"}"#);
            let v = g.finish_batch(1);
            match i {
                3 => assert!(matches!(v, LoopVerdict::Nudge(_))),
                6 => assert!(matches!(v, LoopVerdict::Break(_))),
                _ => assert_eq!(v, LoopVerdict::Continue),
            }
        }
    }

    #[test]
    fn ai_in_turn_compaction_preserves_tool_pairing_and_shrinks_budget() {
        let mut messages = vec![
            json!({"role": "system", "content": "sys"}),
            json!({"role": "user", "content": "old q"}),
            json!({"role": "assistant", "content": "old a"}),
            json!({"role": "user", "content": "current prompt"}),
        ];
        let mut turn_start_idx = messages.len();
        let mut folded_rounds = 0usize;
        let mut folded_counts = std::collections::BTreeMap::new();
        let mut tool_logs = Vec::new();
        for i in 0..16usize {
            let id = format!("call_{i}");
            messages.push(json!({
                "role": "assistant",
                "content": format!("step {i}"),
                "reasoning_content": "思".repeat(800),
                "tool_calls": [{"id": id, "type": "function", "function": {"name": "inspect_sheet", "arguments": "{\"range\":\"A1\"}"}}]
            }));
            messages.push(json!({
                "role": "tool",
                "tool_call_id": id,
                "content": json!({"ok": true, "sheet": "Sheet1", "range": "A1:Z20", "cells": "x".repeat(4000)}).to_string()
            }));
            tool_logs.push(format!("读取 Sheet1!A{}", i + 1));
        }

        let before = messages_byte_len(&messages);
        let shrank = compact_turn_messages(
            &mut messages,
            &mut turn_start_idx,
            &mut folded_rounds,
            &mut folded_counts,
            32 * 1024,
            4,
            &tool_logs,
            false,
        );
        assert!(shrank);
        assert!(messages_byte_len(&messages) < before);
        // System + active prompt untouched; no orphaned tool messages anywhere.
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[turn_start_idx - 1]["content"], "current prompt");
        for (idx, msg) in messages.iter().enumerate() {
            if msg["role"] == "tool" {
                assert!(idx > 0 && messages[idx - 1]["role"] == "assistant" || messages[idx - 1]["role"] == "tool");
            }
        }

        // Aggressive emergency overflow compaction drops cross-turn history & folds older rounds cleanly.
        let before_em = messages_byte_len(&messages);
        let shrank_em = compact_turn_messages(
            &mut messages,
            &mut turn_start_idx,
            &mut folded_rounds,
            &mut folded_counts,
            4 * 1024,
            2,
            &tool_logs,
            true,
        );
        assert!(shrank_em);
        assert!(messages_byte_len(&messages) < before_em);
        assert!(folded_rounds >= 1);
        assert_eq!(turn_start_idx, 2, "old wire_history pair should drop first on emergency overflow");
        assert!(messages[turn_start_idx]["content"].as_str().unwrap().starts_with(FOLD_SUMMARY_MARKER));
    }

    #[test]
    fn ai_calculation_waits_for_background_recalc_and_rechecks_observed_cells() {
        for observed_cell_changed in [false, true] {
            let ctx = egui::Context::default();
            let mut app = pending_app(&ctx);
            app.wb.sheet_mut(0).set(0, 0, number(1.0));
            app.wb.sheet_mut(0).set(
                0,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("A1*2".into()),
                },
            );
            let sheet = app.wb.sheet(0).name.clone();
            let read = call("read", "inspect_sheet", json!({"sheet": sheet, "range": "A1:B1"}));
            // A1 was previously observed. B1's formula has not been read until its
            // pending calculation finishes below.
            app.note_ai_footprint(&read.spec, &json!({"sheet": sheet, "range": "A1"}));
            app.refresh_ai_baseline();
            app.wb.calc_pending = true;
            let AiToolOutput::Calculating(job) = app.execute_ai_tool(&read.spec, &ctx) else {
                panic!("pending values need calculation")
            };
            let sheet = app.ai_read_sheet(&read.spec);
            let sheet_revs = app.ai_sheet_revs_now();
            app.ai.active_round.as_mut().unwrap().calculation = Some(PendingCalculation::Tool { call: read, job, sheet, sheet_revs });
            app.sel = (8, 8);
            app.sel_end = app.sel;
            if observed_cell_changed {
                app.wb.sheet_mut(0).set(0, 0, number(5.0));
                app.doc_gen += 1;
            }
            let start = Instant::now();
            while app
                .ai
                .active_round
                .as_ref()
                .is_some_and(|t| t.calculation.is_some())
            {
                assert!(start.elapsed() < Duration::from_secs(10), "{}", app.ai.status_hint);
                app.poll_ai(&ctx);
                std::thread::sleep(Duration::from_millis(5));
            }
            let last = app.ai.messages.last().unwrap();
            if observed_cell_changed {
                assert!(!app.ai.busy);
                assert!(last.tool_logs.is_empty());
                assert!(app.ai.status_hint.contains("变化"), "{}", app.ai.status_hint);
            } else {
                assert_eq!(last.tool_logs.len(), 1);
                // The regular background job calculated the live workbook; nothing is left pending.
                assert!(!app.wb.calc_pending && !app.tasks.recalc_pending());
                assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(2.0));
                let turn = app.ai.active_round.as_ref().unwrap();
                let observation = turn.messages.last().unwrap()["content"].as_str().unwrap();
                assert!(observation.contains(r#""value":"2""#), "{observation}");
            }
            app.stop_ai_generation();
        }
    }

    #[test]
    fn ai_history_retains_bounded_complete_turns() {
        let mut state = AiState::default();
        for i in 0..25 {
            state.remember(format!("q{i}"), format!("a{i}"));
        }
        assert_eq!(state.wire_history.len(), HISTORY_TURNS);
        assert_eq!(state.wire_history.back().unwrap().1, "a24");
        for _ in 0..5 {
            state.remember("问".repeat(HISTORY_BYTES), "答".repeat(HISTORY_BYTES));
        }
        let bytes: usize = state
            .wire_history
            .iter()
            .map(|(p, a)| p.len() + a.len())
            .sum();
        assert!(bytes <= HISTORY_BYTES);
        assert!(state.wire_history.back().unwrap().0.ends_with("已截短）"));
    }

    #[test]
    fn ai_scattered_set_cells_footprint_compacts_without_false_bounding_box_conflict() {
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "w1",
                "set_cells",
                json!({"edits": [
                    {"cell": "A1", "value": 10},
                    {"cell": "E10", "value": 20},
                    {"cell": "C5", "value": 30}
                ]}),
            )]),
            &ctx,
        );
        let turn = app.ai.active_round.as_ref().unwrap();
        assert_eq!(turn.footprint.len(), 1, "scattered set_cells must compact into one Footprint");
        assert!(matches!(turn.footprint[0].target, FootprintTarget::Cells(ref v) if v.len() == 3));

        // Editing an unrelated cell INSIDE the A1:E10 bounding box must NOT trigger conflict.
        app.wb.sheet_mut(0).set(1, 1, number(999.0));
        app.doc_gen += 1;
        assert!(
            app.ai_turn_still_valid().is_ok(),
            "editing unrelated B2 inside A1:E10 bounding box must not trigger conflict"
        );

        // Editing one of the actual set_cells coordinates MUST trigger conflict.
        app.wb.sheet_mut(0).set(4, 2, number(31.0));
        app.doc_gen += 1;
        assert!(
            app.ai_turn_still_valid().is_err(),
            "editing targeted C5 must trigger conflict"
        );
        app.stop_ai_generation();
    }

    #[test]
    fn phase5_bg_gate_ai_turn_invalidates_on_coord_epoch_and_keeps_unrelated_cell_edit() {
        use sheetcore::structural::{Structural, apply_structural_wb};

        let _env = crate::test_env::TestEnv::new("phase5-bg-gate-ai-turn");
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.add_sheet();
        app.refresh_ai_baseline();
        app.wb.sheet_mut(0).set(0, 0, number(10.0));
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call("read", "inspect_sheet", json!({"range": "A1"}))]),
            &ctx,
        );
        assert_eq!(app.ai.messages.last().unwrap().tool_logs.len(), 1);

        // Ordinary non-coordinate cell edit on another sheet must NOT invalidate the turn.
        app.wb.sheet_mut(1).set(4, 4, number(99.0));
        app.doc_gen += 1;
        assert!(app.ai_turn_still_valid().is_ok());

        // Cross-sheet structural mutation advances wb.coord_epoch() (even without bumping doc_gen).
        apply_structural_wb(&mut app.wb, 1, &Structural::InsertRows { at: 0, n: 1 });
        app.ai.busy = false;
        assert!(!app.can_retry_ai_round());
        assert!(!app.can_retry_ai_round_ui());
        app.ai.busy = true;
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call("w", "set_cells", json!({"edits": [{"cell": "B1", "value": 7}]}))]),
            &ctx,
        );
        assert!(!app.ai.busy);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        let err = app.ai.messages.last().unwrap().error.as_deref().unwrap();
        assert!(err.contains("结构") || err.contains("变化"), "{err}");

        // Confirmation card also rejects when wb.coord_epoch() advances while awaiting approval.
        let mut app2 = pending_app(&ctx);
        app2.add_sheet();
        app2.refresh_ai_baseline();
        app2.wb.sheet_mut(0).set(0, 0, number(55.0));
        app2.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "clr",
                "data_operation",
                json!({"op": "clear_contents", "range": "A1"}),
            )]),
            &ctx,
        );
        assert!(app2.ai.confirmation_label.is_some());
        apply_structural_wb(&mut app2.wb, 1, &Structural::InsertCols { at: 0, n: 1 });
        app2.answer_ai_confirmation(true, &ctx);
        assert!(app2.ai.messages.last().unwrap().error.is_some());
        assert_eq!(app2.wb.sheet(0).value(0, 0), Value::Number(55.0));
    }

    #[test]
    fn python_preflight_refuses_invalid_script_before_confirmation() {
        let _env = crate::test_env::TestEnv::new("preview-refusal");
        let ctx = egui::Context::default();
        for mode in [AiExecutionMode::Confirm, AiExecutionMode::Turbo] {
            let mut app = pending_app(&ctx);
            app.ai.cfg.execution_mode = mode;
            run(&mut app, &ctx, "invalid", "wb_set_cell(1,1,100)\nwb_set_cell(row=0,col=2,value=1)");
            assert!(app.ai.confirmation_label.is_none() && app.ai.pending_python.is_none());
            assert!(!app.undo.can_undo());
            assert_eq!(app.wb.sheet(0).value(0,0), Value::Empty);
            let turn = app.ai.active_round.as_ref().unwrap();
            assert!(turn.sandbox_session.is_none());
            let msg = turn.messages.iter().find(|m|m["tool_call_id"]=="invalid").unwrap();
            let result: JsonValue = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
            assert_eq!(result["error_code"], "python_preflight");
            assert_eq!(result["executed"], false);
            assert!(result["error"].as_str().unwrap().contains("行号"));
            assert!(result["hint"].is_string());
        }
    }

    #[test]
    fn rejected_preflight_preserves_batch_cursor_and_warm_bindings() {
        let _env = crate::test_env::TestEnv::new("preflight-batch");
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        run(&mut app, &ctx, "bind", "wb_set_cell = lambda x: x+1");
        app.finish_ai_round(String::new(), None, Ok(vec![call("bad_batch", "run_python",
            json!({"code":"wb_read_range(sheet='超时统计')","batch_id":"group","batch_index":1,"batch_count":2}))]), &ctx);
        finish_calculations(&mut app, &ctx);
        if let Some(cancel) = app.ai.cancel.take() { cancel.cancel(); }
        app.ai.rx = None;
        let turn = app.ai.active_round.as_ref().unwrap();
        let msg = turn.messages.iter().find(|m| m["tool_call_id"]=="bad_batch").unwrap();
        let result: JsonValue = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["batch"]["next_batch"], 1, "{result}");
        assert_eq!(result["batch"]["completed"], 0);
        assert_eq!(result["executed"], false);
        assert!(!result["hint"].as_str().unwrap().contains("重置"));
        assert!(turn.execution.completion_note().is_some());
        run(&mut app, &ctx, "reuse", "wb_set_cell(41)");
        let turn = app.ai.active_round.as_ref().unwrap();
        let msg = turn.messages.iter().find(|m|m["tool_call_id"]=="reuse").unwrap();
        let result: JsonValue = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["value"],42,"{result}");
        app.finish_ai_round("完成".into(),None,Ok(vec![]),&ctx);
        assert!(app.ai.busy);
        assert!(app.ai.active_round.as_ref().unwrap().messages.last().unwrap()["content"].as_str().unwrap().contains("next_batch"));
        app.stop_ai_generation();
    }

    #[test]
    fn preflight_cancel_or_changed_revision_never_creates_an_approval() {
        let _env = crate::test_env::TestEnv::new("preview-stale");
        let ctx = egui::Context::default();
        for cancel in [false,true] {
            let mut app = pending_app(&ctx);
            app.finish_ai_round(String::new(), None, Ok(vec![call("check","run_python",
                json!({"summary":"write","code":"wb_set_cell(1,1,12)"}))]), &ctx);
            assert!(matches!(app.ai.active_round.as_ref().unwrap().calculation, Some(PendingCalculation::Preflight{..})));
            if cancel {app.stop_ai_generation();} else {app.doc_gen += 1;}
            app.poll_ai(&ctx);
            assert!(!app.ai.busy && app.ai.confirmation_label.is_none());
            assert_eq!(app.wb.sheet(0).value(0,0), Value::Empty);
            assert!(!app.undo.can_undo());
        }
    }

    #[test]
    fn match_keys_runs_in_real_worker_and_preserves_ambiguous_rows() {
        let _env = crate::test_env::TestEnv::new("native-keys");
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        let messages = app.ai_prompt_messages("请按货号匹配商品图片");
        let system = messages[0]["content"].as_str().unwrap();
        assert!(system.contains("match_keys") && system.contains(crate::ai_sandbox::runtime::VERSION));
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;
        run(&mut app, &ctx, "keys", "match_keys(['01','1','2','3','3',None], ['1','2','2','01','3'])");
        let turn = app.ai.active_round.as_ref().unwrap();
        let msg = turn.messages.iter().find(|m|m["tool_call_id"]=="keys").unwrap();
        let result: JsonValue = serde_json::from_str(msg["content"].as_str().unwrap()).unwrap();
        assert_eq!(result["value"]["indices"], json!([3,0,null,null,null,null]), "{result}");
        assert_eq!(result["value"]["ambiguous"], json!([2]));
        assert_eq!(result["value"]["duplicate_keys"], json!([3,4]));
        assert!(!app.undo.can_undo());
    }

    #[test]
    fn ai_run_python_turn_confirmation_async_poll_cancel_and_undo() {
        let _env = crate::test_env::TestEnv::new("ai_run_python_turn_async");
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);

        // 1) Calling run_python MUST pause at confirmation card even with confirm_blank_writes=false
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "py_1",
                "run_python",
                json!({
                    "summary": "异步执行 Python 写入 A1:B1",
                    "code": "wb_set_cell(1, 1, '编号')\nwb_set_cell(1, 2, 42)\n'ok_py'\n"
                }),
            )]),
            &ctx,
        );
        finish_calculations(&mut app, &ctx);
        assert_eq!(
            app.ai.confirmation_label.as_deref(),
            Some("异步执行 Python 写入 A1:B1")
        );
        assert!(app.ai.pending_python.is_some());
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);

        // 2) Approving launches non-blocking PendingCalculation::PythonSandbox
        app.answer_ai_confirmation(true, &ctx);
        assert!(app.ai.pending_python.is_none());
        assert!(matches!(
            app.ai.active_round.as_ref().and_then(|t| t.calculation.as_ref()),
            Some(PendingCalculation::PythonSandbox { .. })
        ));

        // 3) Poll until worker finishes and atomically commits to SheetApp
        finish_calculations(&mut app, &ctx);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("编号".into()));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(42.0));
        assert!(!app.ai.messages.last().unwrap().undo_ids.is_empty());

        // 4) Stop follow-up HTTP round and verify single-click AI undo reverts everything
        app.stop_ai_generation();
        app.undo_last_ai_change();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);

        // 5) Verify stop_ai_generation() cancels a running loop script immediately without touching workbook
        let mut app2 = pending_app(&ctx);
        app2.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "py_loop",
                "run_python",
                json!({
                    "summary": "长时间循环测试取消",
                    "code": "wb_set_cell(1, 1, 'should_not_commit')\nwhile True:\n    pass\n"
                }),
            )]),
            &ctx,
        );
        finish_calculations(&mut app2, &ctx);
        assert!(app2.ai.pending_python.is_some());
        app2.answer_ai_confirmation(true, &ctx);
        assert!(matches!(
            app2.ai.active_round.as_ref().and_then(|t| t.calculation.as_ref()),
            Some(PendingCalculation::PythonSandbox { .. })
        ));
        let t0 = Instant::now();
        app2.stop_ai_generation();
        assert!(!app2.ai.busy);
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert_eq!(app2.wb.sheet(0).value(0, 0), Value::Empty);
    }

    #[test]
    fn ai_sandbox_live_progress_formats_counters_and_updates_status_hint_while_polling() {
        let _env = crate::test_env::TestEnv::new("ai_sandbox_live_progress");
        assert_eq!(
            format_sandbox_progress(&crate::ai_sandbox::SandboxProgressSnapshot {
                elapsed_ms: 1200,
                cells_written: 0,
                images_inserted: 0,
                files_exported: 0,
                host_calls: 0,
            }),
            "正在隔离沙箱中执行脚本 (1.2s)…"
        );
        assert_eq!(
            format_sandbox_progress(&crate::ai_sandbox::SandboxProgressSnapshot {
                elapsed_ms: 3200,
                cells_written: 90,
                images_inserted: 45,
                files_exported: 0,
                host_calls: 46,
            }),
            "沙箱执行中 (3.2s)：已插图 45 张 · 已写 90 格"
        );
        assert_eq!(
            format_sandbox_progress(&crate::ai_sandbox::SandboxProgressSnapshot {
                elapsed_ms: 4500,
                cells_written: 0,
                images_inserted: 0,
                files_exported: 3,
                host_calls: 4,
            }),
            "沙箱执行中 (4.5s)：已导出 3 个文件"
        );
        assert_eq!(
            format_sandbox_progress(&crate::ai_sandbox::SandboxProgressSnapshot {
                elapsed_ms: 800,
                cells_written: 0,
                images_inserted: 0,
                files_exported: 0,
                host_calls: 2,
            }),
            "沙箱执行中 (0.8s)：已执行 2 次宿主调用"
        );

        // Live poll_ai surfaces atomic SandboxProgress updates into self.ai.status_hint
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        let progress = Arc::new(crate::ai_sandbox::SandboxProgress::new());
        let (_tx, rx) = mpsc::channel::<SandboxJobResult>();
        let cancel = crate::ai_sandbox::SandboxCancel::new();
        let rev = app.ai_calc_revision();
        app.ai.active_round.as_mut().unwrap().calculation =
            Some(PendingCalculation::PythonSandbox {
                call: call("py_live", "run_python", json!({"summary": "进度测试", "code": "1"})),
                summary: "进度测试".into(),
                expected_revision: rev,
                job: PendingSandboxJob {
                    snapshot_requests: mpsc::channel().1,
                    rx,
                    cancel,
                    progress: progress.clone(),
                },
            });

        app.poll_ai(&ctx);
        assert!(
            app.ai.status_hint.starts_with("正在隔离沙箱中执行脚本 ("),
            "{}",
            app.ai.status_hint
        );

        progress.add_cells(12);
        progress.inc_images();
        progress.inc_images();
        progress.inc_exported();
        app.poll_ai(&ctx);
        assert!(app.ai.status_hint.contains("沙箱执行中 ("), "{}", app.ai.status_hint);
        assert!(app.ai.status_hint.contains("已插图 2 张"), "{}", app.ai.status_hint);
        assert!(app.ai.status_hint.contains("已写 12 格"), "{}", app.ai.status_hint);
        assert!(app.ai.status_hint.contains("已导出 1 个文件"), "{}", app.ai.status_hint);
        app.stop_ai_generation();
    }

    #[test]
    fn ai_sandbox_error_steering_hint_covers_recoverable_patterns_without_false_positives() {
        // 1) Stdlib NameError hints (including Path & Decimal)
        for (ident, expected_import) in [
            ("os", "import os"),
            ("pathlib", "import pathlib"),
            ("Path", "from pathlib import Path"),
            ("re", "import re"),
            ("json", "import json"),
            ("csv", "import csv"),
            ("decimal", "import decimal"),
            ("Decimal", "from decimal import Decimal"),
            ("math", "import math"),
            ("datetime", "import datetime"),
            ("collections", "import collections"),
            ("itertools", "import itertools"),
            ("fnmatch", "import fnmatch"),
            ("statistics", "import statistics"),
            ("random", "import random"),
            ("time", "import time"),
        ] {
            let msg = format!("NameError: name '{ident}' is not defined");
            let hint = sandbox_error_steering_hint(&msg)
                .unwrap_or_else(|| panic!("expected steering hint for {msg}"));
            assert!(
                hint.contains(expected_import),
                "hint for {msg} should mention `{expected_import}`: {hint}"
            );
        }

        // 2) Path.relative_to / is_relative_to / parents AttributeError
        for attr in ["relative_to", "is_relative_to", "parents"] {
            let msg = format!("AttributeError: 'PosixPath' object has no attribute '{attr}'");
            let hint = sandbox_error_steering_hint(&msg)
                .unwrap_or_else(|| panic!("expected steering hint for {msg}"));
            assert!(
                hint.contains("os.path.relpath") && hint.contains("removeprefix"),
                "hint for {msg}: {hint}"
            );
        }

        // 3) Monty 1.7.0 NotImplementedError for yield & del
        let yield_hint = sandbox_error_steering_hint(
            "NotImplementedError: The monty syntax parser does not yet support yield expressions",
        )
        .expect("yield hint");
        assert!(yield_hint.contains("list"), "{yield_hint}");

        let del_hint = sandbox_error_steering_hint(
            "NotImplementedError: The monty syntax parser does not yet support the 'del' statement",
        )
        .expect("del hint");
        assert!(del_hint.contains("pop"), "{del_hint}");

        // 4) ModuleNotFoundError for missing stdlib / 3rd-party packages
        let glob_hint =
            sandbox_error_steering_hint("ModuleNotFoundError: No module named 'glob'")
                .expect("glob hint");
        assert!(
            glob_hint.contains("list_files('/input', recursive=True, include_dirs=True)")
                && glob_hint.contains("rglob"),
            "{glob_hint}"
        );

        for pkg in ["PIL", "PIL.Image", "Pillow", "cv2", "imageio"] {
            let hint = sandbox_error_steering_hint(&format!(
                "ModuleNotFoundError: No module named '{pkg}'"
            ))
            .unwrap_or_else(|| panic!("expected hint for {pkg}"));
            assert!(
                hint.contains("image_info") && hint.contains("wb_insert_images"),
                "{pkg} -> {hint}"
            );
        }

        for pkg in ["openpyxl", "pandas", "xlrd"] {
            let hint = sandbox_error_steering_hint(&format!(
                "ModuleNotFoundError: No module named '{pkg}'"
            ))
            .unwrap_or_else(|| panic!("expected hint for {pkg}"));
            assert!(
                hint.contains("read_table")
                    && hint.contains("wb_set_cells")
                    && hint.contains("export_filtered_xlsx"),
                "{pkg} -> {hint}"
            );
        }

        for pkg in ["io", "shutil", "mimetypes"] {
            let hint = sandbox_error_steering_hint(&format!(
                "ModuleNotFoundError: No module named '{pkg}'"
            ))
            .unwrap_or_else(|| panic!("expected hint for {pkg}"));
            assert!(
                hint.contains("read_text") && hint.contains("list_files"),
                "{pkg} -> {hint}"
            );
        }

        // 5) Timeout (English & Chinese user_message, including wall/idle/feed/turn variants)
        for msg in [
            "TimeoutError: sandbox wall-clock time limit exceeded (300000 ms)",
            "Python 沙箱长时间无响应（空闲超时，总耗时 45000 ms），子进程已安全终止。",
            "Python 沙箱执行超过总时长上限（已耗时 300000 ms），子进程已安全终止。",
            "Python 沙箱单轮连续计算超时（已耗时 30000 ms），子进程已安全终止。",
        ] {
            let hint = sandbox_error_steering_hint(msg).expect("timeout hint");
            assert!(
                hint.contains("list_files('/input', recursive=True, include_dirs=True)")
                    && hint.contains("wb_insert_images"),
                "{msg} -> {hint}"
            );
        }

        // 6) PermissionError on /files or /output
        for msg in [
            "PermissionError: path '/files/a.txt' is not mounted",
            "PermissionError: '/output' is not readable",
        ] {
            let hint = sandbox_error_steering_hint(msg).expect("virtual path hint");
            assert!(
                hint.contains("/files") && hint.contains("/output") && hint.contains("export_"),
                "{msg} -> {hint}"
            );
        }

        // 7) Negative cases: no false positives on substring collisions or unrelated errors
        for msg in [
            "NameError: name 'score' is not defined",
            "NameError: name 'cost' is not defined",
            "Traceback:\n  import os\nNameError: name 'my_var' is not defined",
            "ModuleNotFoundError: No module named 'asyncio'",
            "PermissionError: '/secret.txt' is outside allowed mounts",
            "ValueError: invalid literal for int() with base 10: 'abc'",
        ] {
            assert_eq!(
                sandbox_error_steering_hint(msg),
                None,
                "unexpected hint for `{msg}`"
            );
        }
    }

    #[test]
    fn ai_run_python_warm_session_persists_state_across_calls_and_recovers_after_script_error() {
        let _env = crate::test_env::TestEnv::new("ai_run_python_warm_session");
        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.ai.cfg.execution_mode = AiExecutionMode::Turbo;

        // 1) First call imports `os` and defines `shared_val = 41`
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "py_warm_1",
                "run_python",
                json!({
                    "summary": "初始化会话变量",
                    "code": "import os\nshared_val = 41\nwb_set_cell(1, 1, shared_val)\nshared_val\n"
                }),
            )]),
            &ctx,
        );
        finish_calculations(&mut app, &ctx);
        if let Some(c) = app.ai.cancel.take() {
            c.cancel();
        }
        app.ai.rx = None;
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(41.0));
        assert!(
            app.ai
                .active_round
                .as_ref()
                .and_then(|t| t.sandbox_session.as_ref())
                .is_some_and(crate::ai_sandbox::SandboxSession::is_alive),
            "warm SandboxSession should remain alive on ActiveTurn after successful run_python"
        );

        // 2) Second call raises a recoverable ScriptError (missing `import re`)
        //    -> workbook stays untouched, observation carries structured steering `hint`,
        //       and the warm session stays alive!
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "py_warm_err",
                "run_python",
                json!({
                    "summary": "触发可恢复脚本错误",
                    "code": "wb_set_cell(1, 2, 'must_not_commit')\nre.match('a', 'a')\n"
                }),
            )]),
            &ctx,
        );
        finish_calculations(&mut app, &ctx);
        if let Some(c) = app.ai.cancel.take() {
            c.cancel();
        }
        app.ai.rx = None;
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        let err_obs_text = app
            .ai
            .active_round
            .as_ref()
            .unwrap()
            .messages
            .iter()
            .rev()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == "py_warm_err")
            .and_then(|m| m["content"].as_str())
            .expect("error tool observation");
        let err_obs: JsonValue = serde_json::from_str(err_obs_text).unwrap();
        assert_eq!(err_obs["ok"], false, "{err_obs}");
        assert!(
            err_obs["hint"]
                .as_str()
                .is_some_and(|h| h.contains("import re")),
            "expected steering hint for missing `re`: {err_obs}"
        );
        assert!(
            app.ai
                .active_round
                .as_ref()
                .and_then(|t| t.sandbox_session.as_ref())
                .is_some_and(crate::ai_sandbox::SandboxSession::is_alive),
            "warm SandboxSession should survive recoverable ScriptError"
        );

        // 3) Third call reuses `shared_val` and `os` from Call 1 without re-importing!
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "py_warm_2",
                "run_python",
                json!({
                    "summary": "复用热会话变量与导入",
                    "code": "joined = os.path.join('/input', 'x')\nwb_set_cell(1, 2, shared_val + 1)\nwb_set_cell(1, 3, joined)\nshared_val + 1\n"
                }),
            )]),
            &ctx,
        );
        finish_calculations(&mut app, &ctx);
        if let Some(c) = app.ai.cancel.take() {
            c.cancel();
        }
        app.ai.rx = None;
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(42.0));
        assert_eq!(
            app.wb.sheet(0).value(0, 2),
            Value::Text("/input/x".into())
        );

        // 4) Adding a mount invalidates the cached session (`mounts_match` == false)
        //    so the next call transparently spawns a fresh session seeing `/input`.
        let mount_dir = _env.path("new_mount_dir");
        std::fs::create_dir_all(&mount_dir).unwrap();
        std::fs::write(mount_dir.join("hello.txt"), "mounted_ok").unwrap();
        app.ai.add_sandbox_mount(app.doc_uid, mount_dir);
        app.finish_ai_round(
            String::new(),
            None,
            Ok(vec![call(
                "py_warm_remount",
                "run_python",
                json!({
                    "summary": "挂载变更后重建热会话",
                    "code": "from pathlib import Path\ntxt = Path('/input/hello.txt').read_text()\nwb_set_cell(1, 4, txt)\ntxt\n"
                }),
            )]),
            &ctx,
        );
        finish_calculations(&mut app, &ctx);
        assert_eq!(
            app.wb.sheet(0).value(0, 3),
            Value::Text("mounted_ok".into())
        );

        // 5) Ending the turn drops ActiveTurn and its SandboxSession cleanly
        app.stop_ai_generation();
        assert!(app.ai.active_round.is_none());

        // 6) Sync `execute_ai_tool("run_python")` also attaches structured steering `hint`
        let AiToolOutput::Ready(_, sync_err) = app.execute_ai_tool(
            &ToolCallSpec {
                name: "run_python".into(),
                arguments: json!({
                    "summary": "同步路径提示测试",
                    "code": "import glob\n"
                }),
            },
            &ctx,
        ) else {
            panic!("expected Ready from sync run_python");
        };
        assert_eq!(sync_err["ok"], false, "{sync_err}");
        assert!(
            sync_err["hint"]
                .as_str()
                .is_some_and(|h| h.contains("list_files('/input', recursive=True, include_dirs=True)")),
            "sync run_python error should include steering hint: {sync_err}"
        );
    }

    #[test]
    fn fill_formula_range_permission_denial_has_zero_side_effects_and_large_range_runs_async_with_atomic_undo() {
        let _env = crate::test_env::TestEnv::new("ai_fill_formula_async");
        let ctx = egui::Context::default();

        // 1) Protected sheet denial leaves cells, style table, doc_gen, and undo untouched.
        {
            let mut app = pending_app(&ctx);
            app.wb.sheet_mut(0).protection = Some(Default::default());
            let styles_before = app.wb.styles.len();
            let gen_before = app.doc_gen;
            let res = app.apply_ai_write_tool_for_test(
                &ToolCallSpec {
                    name: "fill_formula_range".into(),
                    arguments: json!({
                        "range": "B1:B2500",
                        "top_left_formula": "=A1*2",
                        "format": "0.00%"
                    }),
                },
                false,
            );
            assert!(res.is_err(), "protected sheet must reject fill_formula_range");
            assert_eq!(app.wb.styles.len(), styles_before, "denied fill must not intern styles");
            assert_eq!(app.doc_gen, gen_before, "denied fill must not bump doc_gen");
            assert!(!app.undo.can_undo(), "denied fill must not push undo entry");
            assert_eq!(app.wb.sheet(0).formula_of(0, 1), None);
        }

        // 2) Large fill_formula_range (> 2,000 cells) prepares formulas off the UI thread,
        //    commits atomically with one undo entry, formats & recalculates accurately, and
        //    reverts completely on single-step undo.
        {
            let mut app = pending_app(&ctx);
            app.set_ai_execution_mode_with_persist(AiExecutionMode::Turbo, false, &ctx);
            for r in 0..2_500u32 {
                app.wb.sheet_mut(0).set(r, 0, number(f64::from(r + 1)));
            }
            app.refresh_ai_baseline();
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "fill_big",
                    "fill_formula_range",
                    json!({
                        "range": "B1:B2500",
                        "top_left_formula": "=A1*10",
                        "format": "#,##0"
                    }),
                )]),
                &ctx,
            );
            assert!(
                matches!(
                    app.ai.active_round.as_ref().and_then(|t| t.calculation.as_ref()),
                    Some(PendingCalculation::FillFormulaPrep { .. })
                ),
                "large fill_formula_range (> 2,000 cells) must launch async FillFormulaPrep"
            );
            finish_calculations(&mut app, &ctx);
            assert_eq!(app.wb.sheet(0).formula_of(0, 1), Some("A1*10"));
            assert_eq!(app.wb.sheet(0).formula_of(2_499, 1), Some("A2500*10"));
            assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(10.0));
            assert_eq!(app.wb.sheet(0).value(2_499, 1), Value::Number(25_000.0));
            let fmt = &app.wb.styles.get(app.wb.sheet(0).style_of(2_499, 1)).format;
            assert_eq!(fmt, "#,##0");
            assert_eq!(app.undo.depth(), (1, 0), "entire 2,500-cell fill must be one atomic undo");

            app.stop_ai_generation();
            assert!(app.apply_undo(false));
            assert_eq!(app.wb.sheet(0).formula_of(0, 1), None);
            assert_eq!(app.wb.sheet(0).formula_of(2_499, 1), None);
            assert_eq!(app.wb.sheet(0).value(2_499, 1), Value::Empty);
        }

        // 3) Stale-revision guard: mutating the workbook while FillFormulaPrep is in flight
        //    aborts commit cleanly with zero cells modified and zero undo entries.
        {
            let mut app = pending_app(&ctx);
            app.set_ai_execution_mode_with_persist(AiExecutionMode::Turbo, false, &ctx);
            app.refresh_ai_baseline();
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "fill_stale",
                    "fill_formula_range",
                    json!({
                        "range": "B1:B2500",
                        "top_left_formula": "=A1+1"
                    }),
                )]),
                &ctx,
            );
            assert!(matches!(
                app.ai.active_round.as_ref().and_then(|t| t.calculation.as_ref()),
                Some(PendingCalculation::FillFormulaPrep { .. })
            ));
            app.doc_gen = app.doc_gen.wrapping_add(1);
            app.poll_ai(&ctx);
            assert!(!app.ai.busy);
            assert!(app.ai.messages.last().unwrap().error.is_some());
            assert_eq!(app.wb.sheet(0).formula_of(0, 1), None);
            assert!(!app.undo.can_undo());
        }
    }

    #[test]
    fn eval_preview_cache_excludes_getpivotdata_and_keys_on_precision_as_displayed() {
        use sheetcore::pivot::Agg;
        use sheetcore::pivot_engine::PivotTableModel;
        use sheetcore::pivot_multi::{AxisField, PivotSpec2 as PivotSpec, ShowAs, ValueField};

        let _env = crate::test_env::TestEnv::new("ai_eval_preview_cache_keys");
        let ctx = egui::Context::default();

        // 1) GETPIVOTDATA (case-insensitive) must NEVER be treated as self-contained or cached,
        //    so a pivot refresh on another source sheet invalidates the observed eval_preview!
        {
            let mut app = pending_app(&ctx);
            app.wb.sheets[0].name = "Data".into();
            app.wb.sheets[0].set(0, 0, Cell { value: Value::Text("区域".into()), formula: None });
            app.wb.sheets[0].set(0, 1, Cell { value: Value::Text("金额".into()), formula: None });
            app.wb.sheets[0].set(1, 0, Cell { value: Value::Text("华东".into()), formula: None });
            app.wb.sheets[0].set(1, 1, number(100.0));
            app.wb.sheets.push(sheetcore::Sheet::new("Report"));
            let source_id = app.wb.sheets[0].identity;
            let spec = PivotSpec {
                source: (0, 0, 1, 1),
                rows: vec![AxisField::plain(0)],
                cols: vec![],
                values: vec![ValueField {
                    col: 1,
                    agg: Agg::Sum,
                    label: None,
                    show_as: ShowAs::Normal,
                    base: None,
                }],
                filters: vec![],
                layout: Default::default(),
            };
            let pivot = PivotTableModel::new(
                "Sales".into(),
                "Data".into(),
                Some(source_id),
                1,
                (0, 0),
                spec,
            );
            let pid = pivot.id;
            app.wb.pivots.push(pivot);
            app.sheet_idx = 1;
            app.recompute_pivot_by_id(pid, "init pivot", false);
            assert!(!eval_preview_is_self_contained(
                &app.wb,
                1,
                r#"=GETPIVOTDATA("金额",$A$1)"#
            ));
            assert!(!eval_preview_is_self_contained(
                &app.wb,
                1,
                r#"=getpivotdata("金额",$A$1)"#
            ));

            app.ai.active_round.as_mut().unwrap().view = app.ai_view_now();
            app.refresh_ai_baseline();
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "pv_preview",
                    "eval_preview",
                    json!({"sheet": "Report", "formula": r#"=getpivotdata("金额",$A$1)"#}),
                )]),
                &ctx,
            );
            finish_calculations(&mut app, &ctx);
            if let Some(c) = app.ai.cancel.take() {
                c.cancel();
            }
            app.ai.rx = None;
            let turn = app.ai.active_round.as_ref().unwrap();
            let obs = turn
                .reads
                .iter()
                .find(|r| r.call.name == "eval_preview")
                .expect("eval_preview read observation");
            assert!(
                matches!(*obs.cache.borrow(), ReadCache::None),
                "GETPIVOTDATA eval_preview must not populate ReadCache::EvalPreview"
            );

            // Change source data on Data sheet and refresh pivot (Report sheet's cells update via pivot).
            // Even if only wb.pivots model cache changed without touching Report cell_version,
            // excluding GETPIVOTDATA forces re-evaluation and detects the stale observation.
            app.wb.sheets[0].set(1, 1, number(250.0));
            app.recompute_pivot_by_id(pid, "refresh pivot", false);
            app.doc_gen = app.doc_gen.wrapping_add(1);
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "pv_write",
                    "set_cells",
                    json!({"sheet": "Report", "edits": [{"cell": "E1", "value": 100}]}),
                )]),
                &ctx,
            );
            assert!(
                app.ai.messages.last().unwrap().error.is_some(),
                "pivot refresh must invalidate prior GETPIVOTDATA eval_preview observation"
            );
            assert_eq!(app.wb.sheet(1).value(0, 4), Value::Empty);
            app.stop_ai_generation();
        }

        // 2) Toggling `wb.precision_as_displayed` must invalidate `ReadCache::EvalPreview`
        //    even when sheet cells & styles_rev did not change!
        //    Put a formula `=1234/1000` (formatted as `0.00`) in A1: under `precision_as_displayed = false`,
        //    `=A1*10` evaluates to 12.34; flipping `wb.precision_as_displayed = true` rounds A1 to 1.23 -> 12.3
        //    without mutating A1's cell_version or display_style_revision!
        {
            let mut app = pending_app(&ctx);
            app.wb.sheet_mut(0).set(
                0,
                0,
                Cell {
                    value: Value::Number(1.234),
                    formula: Some("1234/1000".into()),
                },
            );
            let mut st = app.wb.styles.get(0).clone();
            st.format = "0.00".into();
            let sid = app.wb.styles.intern(st);
            app.wb.sheet_mut(0).set_style(0, 0, sid);
            app.wb.precision_as_displayed = false;
            app.refresh_ai_baseline();

            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "pad_preview",
                    "eval_preview",
                    json!({"formula": "=A1*10"}),
                )]),
                &ctx,
            );
            finish_calculations(&mut app, &ctx);
            if let Some(c) = app.ai.cancel.take() {
                c.cancel();
            }
            app.ai.rx = None;
            {
                let turn = app.ai.active_round.as_ref().unwrap();
                let obs = turn
                    .reads
                    .iter()
                    .find(|r| r.call.name == "eval_preview")
                    .expect("self-contained eval_preview observation");
                assert!(
                    matches!(
                        *obs.cache.borrow(),
                        ReadCache::EvalPreview {
                            precision_as_displayed: false,
                            ..
                        }
                    ),
                    "self-contained eval_preview must record precision_as_displayed in cache key"
                );
            }

            // Flip precision_as_displayed WITHOUT touching A1 or styles_rev -> =A1*10 changes 12.34 -> 12.3!
            app.wb.precision_as_displayed = true;
            app.doc_gen = app.doc_gen.wrapping_add(1);
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "pad_write",
                    "set_cells",
                    json!({"edits": [{"cell": "C1", "value": 12.34}]}),
                )]),
                &ctx,
            );
            assert!(
                app.ai.messages.last().unwrap().error.is_some(),
                "changing wb.precision_as_displayed must invalidate ReadCache::EvalPreview"
            );
            assert_eq!(app.wb.sheet(0).value(0, 2), Value::Empty);
            app.stop_ai_generation();
        }
    }

    #[test]
    #[cfg(windows)]
    fn non_local_recovery_checkpoint_write_error_fails_round_instead_of_swallowing() {
        let env = crate::test_env::TestEnv::new("ai_non_recovery_ckpt_err");
        let book = env.path("book.xlsx");
        std::fs::write(&book, b"book").unwrap();

        // Force checkpoint::save to fail inside isolated TestEnv.
        let local_app = std::path::PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap());
        let cellan_dir = local_app.join("CELLAN");
        std::fs::create_dir_all(&cellan_dir).unwrap();
        std::fs::write(cellan_dir.join("ai_checkpoints"), b"not-a-directory").unwrap();

        let ctx = egui::Context::default();
        let mut app = pending_app(&ctx);
        app.ai.active_round.as_mut().unwrap().local_recovery = false;
        app.ai.active_round.as_mut().unwrap().pending_calls.clear();

        // Enqueue a checkpoint save and flush so the failure has already completed
        // (`write_pending() == false`, `last_write_error == Some(...)`).
        let rev = app.ai_calc_revision();
        app.ai
            .schedule_board
            .enqueue_dummy_save_for_test(&book, rev)
            .expect("initial enqueue succeeds asynchronously");
        app.ai.schedule_board.flush_io();
        assert!(
            !app.ai.schedule_board.write_pending(),
            "fast/completed write must already have write_pending() == false"
        );

        app.continue_ai_tools(&ctx, false);

        assert!(
            !app.ai.busy && app.ai.active_round.is_none(),
            "non-local_recovery round must fail cleanly instead of advancing to next_ai_round"
        );
        assert!(
            app.ai.rx.is_none(),
            "must not launch a follow-up LLM request after checkpoint write failure"
        );
        let err = app
            .ai
            .messages
            .last()
            .and_then(|m| m.error.as_deref())
            .expect("round error must be recorded");
        assert!(
            err.contains("保存任务进度失败"),
            "unexpected checkpoint failure message: {err}"
        );
        assert!(app.ai.schedule_board.take_write_error().is_none());
    }

    #[test]
    fn style_range_over_cap_rejected_axis_fast_path_and_async_large_non_axis_with_stale_cancel() {
        let _env = crate::test_env::TestEnv::new("ai_style_range_cap_and_async");
        let ctx = egui::Context::default();

        // 1) Over-cap non-axis ranges (A1:Z50000 = 1.3M cells, A1:B25001 = 50,002 cells) are
        //    rejected immediately with structured error & zero side effects.
        {
            let mut app = pending_app(&ctx);
            let styles_before = app.wb.styles.len();
            let gen_before = app.doc_gen;
            for (range, expected_cells) in [("A1:Z50000", 1_300_000u64), ("A1:B25001", 50_002u64)] {
                let (_, res) = app.tool_style_range(&json!({
                    "range": range,
                    "bold": true,
                    "fill_hex": "#FFF2CC"
                }));
                assert_eq!(res["ok"], false, "{range}: {res}");
                assert_eq!(res["error_code"], "range_too_large", "{range}: {res}");
                assert_eq!(res["max_cells"], 50_000, "{range}: {res}");
                assert_eq!(res["requested_cells"], expected_cells, "{range}: {res}");
                let err_msg = res["error"].as_str().unwrap_or("");
                assert!(
                    err_msg.contains("拆分") && err_msg.contains("整列/整行"),
                    "error should guide model to split or use axis range: {err_msg}"
                );
            }
            assert_eq!(app.wb.styles.len(), styles_before);
            assert_eq!(app.doc_gen, gen_before);
            assert!(!app.undo.can_undo());
            assert!(app.wb.sheet(0).styles.is_empty());

            // Confirmation staging also rejects over-cap non-axis ranges before previewing.
            let mut over_cap_call = ToolCallSpec {
                name: "style_range".into(),
                arguments: json!({"range": "A1:Z50000", "bold": true}),
            };
            assert!(app.stage_ai_confirmation(&mut over_cap_call).is_err());
        }

        // 2) Whole-column ("B:C") & whole-row ("2:4") axis ranges route through O(spans/pages)
        //    AxisStyles with zero 1M cell expansion and full single-step undo/redo.
        {
            let mut app = pending_app(&ctx);
            let (_, col_res) = app.tool_style_range(&json!({
                "range": "B:C",
                "bold": true,
                "fill_hex": "#DDEEFF"
            }));
            assert_eq!(col_res["ok"], true, "{col_res}");
            let (_, row_res) = app.tool_style_range(&json!({
                "range": "2:4",
                "italic": true,
                "format": "#,##0.00"
            }));
            assert_eq!(row_res["ok"], true, "{row_res}");

            let sh = app.wb.sheet(0);
            assert!(app.wb.styles.get(sh.style_of(500_000, 1)).bold);
            assert_eq!(app.wb.styles.get(sh.style_of(500_000, 2)).fill, Some([0xDD, 0xEE, 0xFF]));
            assert!(app.wb.styles.get(sh.style_of(2, 10_000)).italic);
            assert_eq!(app.wb.styles.get(sh.style_of(3, 10_000)).format, "#,##0.00");
            assert!(
                sh.styles.len() <= 16,
                "axis styling must not expand 1M cell styles (got {})",
                sh.styles.len()
            );

            // Outer border on whole-column axis is cleanly rejected by AiStyleSpec.
            let (_, outer_axis) = app.tool_style_range(&json!({
                "range": "A:A",
                "borders": "outer"
            }));
            assert_eq!(outer_axis["ok"], false);
            assert!(
                outer_axis["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("outer")),
                "A:A with outer border must hit outer-border validation: {outer_axis}"
            );

            // Undo row style then col style, then redo both.
            assert!(app.apply_undo(false));
            assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(2, 10_000)).italic);
            assert!(app.apply_undo(false));
            assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 1)).bold);
            assert!(app.apply_undo(true));
            assert!(app.wb.styles.get(app.wb.sheet(0).style_of(500_000, 1)).bold);
            assert!(app.apply_undo(true));
            assert!(app.wb.styles.get(app.wb.sheet(0).style_of(2, 10_000)).italic);
        }

        // 3) Large non-axis range (> 2,000 cells, e.g. A1:B1500 = 3,000 cells) with edge borders
        //    runs off the UI thread via PendingCalculation::StyleRangePrep and commits atomically
        //    with single-step undo & redo.
        {
            let mut app = pending_app(&ctx);
            app.set_ai_execution_mode_with_persist(AiExecutionMode::Turbo, false, &ctx);
            app.refresh_ai_baseline();
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "style_big",
                    "style_range",
                    json!({
                        "range": "A1:B1500",
                        "bold": true,
                        "fill_hex": "#FFF2CC",
                        "borders": "outer"
                    }),
                )]),
                &ctx,
            );
            assert!(
                matches!(
                    app.ai.active_round.as_ref().and_then(|t| t.calculation.as_ref()),
                    Some(PendingCalculation::StyleRangePrep { .. })
                ),
                "large non-axis style_range (> 2,000 cells) must launch async StyleRangePrep"
            );
            finish_calculations(&mut app, &ctx);

            let sh = app.wb.sheet(0);
            let tl = app.wb.styles.get(sh.style_of(0, 0));
            let br = app.wb.styles.get(sh.style_of(1_499, 1));
            let mid_left = app.wb.styles.get(sh.style_of(750, 0));
            assert!(tl.bold && tl.fill == Some([0xFF, 0xF2, 0xCC]));
            assert!(tl.border[0].style == 1 && tl.border[2].style == 1 && tl.border[1].style == 0 && tl.border[3].style == 0);
            assert!(br.bold && br.fill == Some([0xFF, 0xF2, 0xCC]));
            assert!(br.border[1].style == 1 && br.border[3].style == 1 && br.border[0].style == 0 && br.border[2].style == 0);
            assert!(mid_left.bold && mid_left.border[0].style == 1 && mid_left.border[1].style == 0 && mid_left.border[2].style == 0 && mid_left.border[3].style == 0);
            assert!(!app.wb.styles.get(sh.style_of(1_500, 0)).bold);
            assert_eq!(app.undo.depth(), (1, 0), "entire 3,000-cell style must be one atomic undo");

            app.stop_ai_generation();
            assert!(app.apply_undo(false));
            assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
            assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(1_499, 1)).bold);
            assert!(app.apply_undo(true));
            assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
            assert!(app.wb.styles.get(app.wb.sheet(0).style_of(1_499, 1)).bold);
        }

        // 4) Stale cancellation fence: editing the workbook (doc_gen) OR switching workbook tabs
        //    (doc_uid) while StyleRangePrep is in flight aborts commit cleanly with zero changes.
        {
            // 4a) Concurrent edit bumps doc_gen.
            let mut app = pending_app(&ctx);
            app.set_ai_execution_mode_with_persist(AiExecutionMode::Turbo, false, &ctx);
            app.refresh_ai_baseline();
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "style_stale_edit",
                    "style_range",
                    json!({"range": "C1:D1500", "bold": true}),
                )]),
                &ctx,
            );
            assert!(matches!(
                app.ai.active_round.as_ref().and_then(|t| t.calculation.as_ref()),
                Some(PendingCalculation::StyleRangePrep { .. })
            ));
            app.doc_gen = app.doc_gen.wrapping_add(1);
            app.poll_ai(&ctx);
            assert!(!app.ai.busy);
            assert!(app.ai.messages.last().unwrap().error.is_some());
            assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 2)).bold);
            assert!(!app.undo.can_undo());

            // 4b) Switching workbook tabs changes doc_uid.
            let mut app = pending_app(&ctx);
            app.set_ai_execution_mode_with_persist(AiExecutionMode::Turbo, false, &ctx);
            app.refresh_ai_baseline();
            app.finish_ai_round(
                String::new(),
                None,
                Ok(vec![call(
                    "style_stale_tab",
                    "style_range",
                    json!({"range": "C1:D1500", "bold": true}),
                )]),
                &ctx,
            );
            assert!(matches!(
                app.ai.active_round.as_ref().and_then(|t| t.calculation.as_ref()),
                Some(PendingCalculation::StyleRangePrep { .. })
            ));
            app.doc_uid = app.doc_uid.wrapping_add(100);
            app.poll_ai(&ctx);
            assert!(!app.ai.busy);
            assert!(app.ai.messages.last().unwrap().error.is_some());
            assert!(!app.wb.styles.get(app.wb.sheet(0).style_of(0, 2)).bold);
            assert!(!app.undo.can_undo());
        }

        // 5) Protected sheet denial leaves styles, doc_gen, and undo untouched.
        {
            let mut app = pending_app(&ctx);
            app.wb.sheet_mut(0).protection = Some(Default::default());
            let styles_before = app.wb.styles.len();
            let gen_before = app.doc_gen;
            let (_, denied) = app.tool_style_range(&json!({
                "range": "A1:B1500",
                "bold": true,
                "fill_hex": "#FFEEEE"
            }));
            assert_eq!(denied["ok"], false, "{denied}");
            assert_eq!(app.wb.styles.len(), styles_before);
            assert_eq!(app.doc_gen, gen_before);
            assert!(!app.undo.can_undo());
        }
    }
}

#[cfg(test)]
impl SheetApp {
    pub(crate) fn bench_ai_set_cells_footprint(&mut self, edits: usize) -> std::time::Duration {
        let sheet_name = self.wb.sheet(0).name.clone();
        let edit_vals: Vec<JsonValue> = (0..edits)
            .map(|i| json!({ "cell": format!("A{}", i + 1), "value": i }))
            .collect();
        let call = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({ "sheet": sheet_name, "edits": edit_vals }),
        };
        self.ai.active_round = Some(ActiveTurn {
            prompt: "bench".into(),
            cfg: self.ai.cfg.clone(),
            messages: Vec::new(),
            turn_start_idx: 0,
            folded_rounds: 0,
            folded_tool_counts: std::collections::BTreeMap::new(),
            overflow_compactions: 0,
            guard: TurnGuard::default(),
            execution: Default::default(),
            plan: None,
            local_recovery: false,
            pending_calls: VecDeque::new(),
            calculation: None,
            sandbox_session: None,
            python_snapshot: None,
            python_tabs: None,
            python_reads: Vec::new(),
            python_reset_pending: false,
            view: self.ai_view_now(),
            footprint: Vec::new(),
            reads: Vec::new(),
            awaiting_write_results: false,
            retry_check: Default::default(),
            revision: (self.doc_gen, self.workspace.wb_epoch),
            gate: crate::bg_gate::CoordGate::workbook(self.doc_uid, &self.wb),
            content_start: 0,
            reasoning_start: 0,
        });
        let t = std::time::Instant::now();
        self.note_ai_footprint(&call, &json!({ "ok": true }));
        self.refresh_ai_baseline();
        let dt = t.elapsed();
        self.ai.active_round = None;
        dt
    }
}
