//! 内置 AI 助手与轻量化表格微内核（Micro-Harness）。
//!
//! 预设对接企业内网模型推理服务，
//! 支持流式对话、思考链折叠展示、无固定轮数上限的自动工具调用与自检修复
//! （内置死循环/连续报错熔断与轮内上下文自动折叠），
//! 且所有写操作统一接入工作簿撤销栈、保护检查与协作编辑锁。

pub(crate) mod business;
#[cfg(test)]
mod checkpoint;
pub(crate) mod native_plan;
#[cfg(test)]
mod business_bench;
#[cfg(test)]
mod model_eval;
mod cell_edits;
use cell_edits::ParsedEdit;
mod config;
pub use config::{AiConfig, AiExecutionMode};
use config::{is_loopback_host,parse_endpoint,ParsedUrl};
mod confirmation;
mod approval_ui;
mod comment_plan;
mod markdown;
#[cfg(test)]
pub(crate) use markdown::{
    TestPerfCounters as MarkdownTestPerfCounters, read_test_galley_builds as read_md_galley_builds,
    read_test_perf_counters as read_md_perf_counters,
    reset_test_perf_counters as reset_md_perf_counters,
};
mod ai_objects_ops;
mod ai_reorder;
mod formula_refs;
mod pasted_paths;
mod attachment_batch;
mod profile;
mod sheet_objects_read;
pub(crate) use ai_objects_ops::ensure_table_headers_kept;
pub(crate) mod style;
use style::{ai_style_modifier, AiStyleSpec, AI_STYLE_RANGE_MAX_CELLS};
mod workbook_commands;
#[cfg(test)]
mod workflow_tests;

use crate::ui_icons::{self, Icon};
use crate::{cell_name, parse_a1_ref, range_label, ui_kit, SheetApp};
use eframe::egui::{self, Align2, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};
use serde_json::{json, Value as JsonValue};
use sheetcore::formula::{self, FValue};
use sheetcore::model::{Cell, Value};
use sheetcore::refs;
use std::collections::BTreeSet;
use std::sync::{mpsc, Arc};

const ERROR_DETAILS_MARKER: &str = "\n技术详情：";
const STEER_TOOL_LOG_PREFIX: &str = "用户插话：";

#[inline]
fn is_steer_tool_log(log: &str) -> bool {
    log.starts_with(STEER_TOOL_LOG_PREFIX)
}

#[inline]
fn steer_tool_log_text(log: &str) -> Option<&str> {
    log.strip_prefix(STEER_TOOL_LOG_PREFIX)
}

pub(crate) fn split_ai_error(err: &str) -> (&str, Option<&str>) {
    let split = err
        .split_once(ERROR_DETAILS_MARKER)
        .or_else(|| err.split_once("\n[详情] "));
    match split {
        Some((summary, details)) => {
            let summary = summary.trim();
            let details = details.trim();
            (summary, (!details.is_empty()).then_some(details))
        }
        None => (err, None),
    }
}

pub(crate) fn format_ai_selection_chip(sheet_name: &str, rect: (u32, u32, u32, u32)) -> String {
    let (r1, c1, r2, c2) = rect;
    if r1 == r2 && c1 == c2 {
        format!("{sheet_name}!{}", cell_name(r1, c1))
    } else {
        format!("{sheet_name}!{}", range_label((r1, c1), (r2, c2)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiExportedFile {
    pub host_path: std::path::PathBuf,
    pub display_name: String,
    pub virtual_path: String,
    pub bytes_written: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AiTimelineToolStatus {
    Running,
    Ok,
    Error,
    Denied,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AiTimelineKind {
    /// Per-round reasoning node keyed by runtime `item_id`.
    Reasoning {
        item_id: u64,
        round: usize,
        text: String,
        /// Cached Unicode scalar count maintained incrementally on delta appends so
        /// frame rendering never rescans `text.chars().count()`.
        char_count: usize,
        /// `true` while this reasoning item is actively streaming.
        live: bool,
    },
    /// Tool execution node keyed by `call_id` (`Running` -> `Ok` / `Error` / `Denied`).
    ToolCall {
        call_id: String,
        tool_name: String,
        title: String,
        arguments_json: String,
        python_code: Option<String>,
        python_meta: Option<String>,
        status: AiTimelineToolStatus,
        output_summary: String,
        output_detail: String,
        duration_ms: u64,
        live_progress: Option<String>,
    },
    /// Dedicated timeline node when `load_skill` completes successfully.
    SkillLoaded {
        call_id: String,
        skill_id: String,
        skill_name: String,
        description: String,
        instructions_preview: String,
        duration_ms: u64,
    },
    /// Mid-turn user steering instruction injected via `EventMsg::SteerApplied`.
    Steer {
        item_id: u64,
        text: String,
        attachments: Vec<String>,
    },
    /// Dedicated amber/warning node emitted when an approval request is denied.
    ApprovalDenied {
        call_id: String,
        tool_name: String,
        reason: String,
    },
    /// Context compaction summary divider/card (`EventMsg::Compacted`).
    Compacted {
        mode_label: String,
        before_items: usize,
        after_items: usize,
        before_tokens: usize,
        after_tokens: usize,
        summary_preview: Option<String>,
    },
    /// Intermediate assistant prose emitted prior to a subsequent tool call round.
    AssistantNote {
        item_id: u64,
        text: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AiTimelineEntry {
    pub kind: AiTimelineKind,
    pub expanded: bool,
    pub user_toggled: bool,
}

impl AiTimelineEntry {
    pub fn new(kind: AiTimelineKind, expanded: bool) -> Self {
        Self {
            kind,
            expanded,
            user_toggled: false,
        }
    }
}

pub(super) fn truncate_timeline_text(raw: &str, max_chars: usize) -> String {
    let total = raw.chars().count();
    if total <= max_chars {
        return raw.to_owned();
    }
    let kept: String = raw.chars().take(max_chars).collect();
    format!("{kept}\n…（已截断，共 {total} 字符）")
}

pub(super) fn format_timeline_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        format!("{}m{}s", ms / 60_000, (ms % 60_000) / 1_000)
    }
}

pub(super) fn summarize_tool_call_title(tool_name: &str, args: &JsonValue) -> String {
    let summary_arg = args
        .get("summary")
        .and_then(JsonValue::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match tool_name {
        "run_python" => summary_arg.map_or_else(
            || "执行 Python 脚本".to_owned(),
            |s| format!("Python · {s}"),
        ),
        "load_skill" => {
            let sid = args
                .get("skill_id")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            sid.map_or_else(
                || "加载领域技能".to_owned(),
                |id| format!("加载技能 · {id}"),
            )
        }
        "list_skills" => "查询可用技能列表".to_owned(),
        "inspect_workbook" => "查看工作簿概览".to_owned(),
        "read_range" => {
            let sheet = args.get("sheet").and_then(JsonValue::as_str).unwrap_or("");
            let range = args.get("range").and_then(JsonValue::as_str).unwrap_or("");
            match (sheet.is_empty(), range.is_empty()) {
                (false, false) => format!("读取 {sheet}!{range}"),
                (true, false) => format!("读取区域 {range}"),
                (false, true) => format!("读取工作表 {sheet}"),
                (true, true) => "读取单元格区域".to_owned(),
            }
        }
        "search_cells" => {
            let q = args
                .get("query")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            q.map_or_else(|| "搜索单元格".to_owned(), |v| format!("搜索「{v}」"))
        }
        "eval_preview" => "公式试算预览".to_owned(),
        "apply_workbook_patch" => summary_arg.unwrap_or("应用工作簿变更").to_owned(),
        "set_cells" => "写入单元格".to_owned(),
        "fill_formula_range" => {
            let range = args.get("range").and_then(JsonValue::as_str).unwrap_or("");
            if range.is_empty() {
                "填充公式区域".to_owned()
            } else {
                format!("填充公式 {range}")
            }
        }
        "style_range" => {
            let range = args.get("range").and_then(JsonValue::as_str).unwrap_or("");
            if range.is_empty() {
                "设置单元格样式".to_owned()
            } else {
                format!("设置样式 {range}")
            }
        }
        "manage_sheet" => "调整工作表".to_owned(),
        "manage_comments" => "管理批注".to_owned(),
        "manage_chart" => "管理图表".to_owned(),
        "manage_pivot" => "管理透视表".to_owned(),
        "manage_rules" => "管理筛选与规则".to_owned(),
        "data_operation" => "执行数据操作".to_owned(),
        "structural_edit" => "调整行列结构".to_owned(),
        _ => summary_arg.unwrap_or(tool_name).to_owned(),
    }
}

/// Pretty-prints a [`JsonValue`] identically to `serde_json::to_string_pretty`
/// while halting traversal immediately once `max_chars` Unicode scalar values
/// have been emitted. Avoids full-tree serialization of large tool arguments
/// (such as 256 KiB Python scripts) on the UI thread.
struct BoundedJsonPrettyPrinter {
    out: String,
    chars: usize,
    max_chars: usize,
    truncated: bool,
    #[cfg(test)]
    visited_nodes: usize,
}

impl BoundedJsonPrettyPrinter {
    fn new(max_chars: usize) -> Self {
        Self {
            out: String::with_capacity(max_chars.min(4_096)),
            chars: 0,
            max_chars,
            truncated: false,
            #[cfg(test)]
            visited_nodes: 0,
        }
    }

    fn with_prefix(prefix: String, prefix_chars: usize, max_chars: usize) -> Self {
        Self {
            out: prefix,
            chars: prefix_chars,
            max_chars,
            truncated: false,
            #[cfg(test)]
            visited_nodes: 0,
        }
    }

    #[inline]
    fn push_char(&mut self, ch: char) -> bool {
        if self.chars >= self.max_chars {
            self.truncated = true;
            return false;
        }
        self.out.push(ch);
        self.chars += 1;
        true
    }

    fn push_str(&mut self, s: &str) -> bool {
        for ch in s.chars() {
            if !self.push_char(ch) {
                return false;
            }
        }
        true
    }

    fn push_indent(&mut self, depth: usize) -> bool {
        let spaces = depth.saturating_mul(2);
        for _ in 0..spaces {
            if !self.push_char(' ') {
                return false;
            }
        }
        true
    }

    fn write_escaped_str(&mut self, s: &str) -> bool {
        if !self.push_char('"') {
            return false;
        }
        for ch in s.chars() {
            let ok = match ch {
                '"' => self.push_str("\\\""),
                '\\' => self.push_str("\\\\"),
                '\x08' => self.push_str("\\b"),
                '\x0c' => self.push_str("\\f"),
                '\n' => self.push_str("\\n"),
                '\r' => self.push_str("\\r"),
                '\t' => self.push_str("\\t"),
                c if (c as u32) < 0x20 => {
                    let b = c as u8;
                    const HEX: &[u8; 16] = b"0123456789abcdef";
                    let buf = [
                        b'\\',
                        b'u',
                        b'0',
                        b'0',
                        HEX[(b >> 4) as usize],
                        HEX[(b & 0x0f) as usize],
                    ];
                    let esc = std::str::from_utf8(&buf).unwrap_or("");
                    self.push_str(esc)
                }
                c => self.push_char(c),
            };
            if !ok {
                return false;
            }
        }
        self.push_char('"')
    }

    fn write_value(&mut self, val: &JsonValue, depth: usize) -> bool {
        #[cfg(test)]
        {
            self.visited_nodes += 1;
        }
        match val {
            JsonValue::Null => self.push_str("null"),
            JsonValue::Bool(true) => self.push_str("true"),
            JsonValue::Bool(false) => self.push_str("false"),
            JsonValue::Number(n) => self.push_str(&n.to_string()),
            JsonValue::String(s) => self.write_escaped_str(s),
            JsonValue::Array(items) => {
                if items.is_empty() {
                    return self.push_str("[]");
                }
                if !self.push_str("[\n") {
                    return false;
                }
                for (i, item) in items.iter().enumerate() {
                    if i > 0 && !self.push_str(",\n") {
                        return false;
                    }
                    if !self.push_indent(depth + 1) || !self.write_value(item, depth + 1) {
                        return false;
                    }
                }
                self.push_char('\n') && self.push_indent(depth) && self.push_char(']')
            }
            JsonValue::Object(map) => self.write_object_filtered(map, depth, |_| false),
        }
    }

    fn write_object_filtered(
        &mut self,
        map: &serde_json::Map<String, JsonValue>,
        depth: usize,
        skip_top_key: impl Fn(&str) -> bool,
    ) -> bool {
        let mut any = false;
        for (k, v) in map {
            if depth == 0 && skip_top_key(k) {
                continue;
            }
            if !any {
                if !self.push_str("{\n") {
                    return false;
                }
                any = true;
            } else if !self.push_str(",\n") {
                return false;
            }
            if !self.push_indent(depth + 1)
                || !self.write_escaped_str(k)
                || !self.push_str(": ")
                || !self.write_value(v, depth + 1)
            {
                return false;
            }
        }
        if !any {
            return self.push_str("{}");
        }
        self.push_char('\n') && self.push_indent(depth) && self.push_char('}')
    }

    fn finish(mut self) -> String {
        if self.truncated {
            self.out
                .push_str(&format!("\n…（已截断，超过 {} 字符）", self.max_chars));
        }
        self.out
    }
}

pub(super) fn pretty_print_json_bounded(val: &JsonValue, max_chars: usize) -> String {
    let mut printer = BoundedJsonPrettyPrinter::new(max_chars);
    let _ = printer.write_value(val, 0);
    printer.finish()
}

fn pretty_print_json_object_filtered_bounded(
    map: &serde_json::Map<String, JsonValue>,
    skip_key: impl Fn(&str) -> bool,
    max_chars: usize,
) -> Option<String> {
    if !map.keys().any(|k| !skip_key(k)) {
        return None;
    }
    let mut printer = BoundedJsonPrettyPrinter::new(max_chars);
    let _ = printer.write_object_filtered(map, 0, skip_key);
    Some(printer.finish())
}

pub(super) fn extract_tool_call_arguments(
    tool_name: &str,
    args: &JsonValue,
) -> (String, Option<String>, Option<String>) {
    if tool_name == "run_python" {
        let python_code = args
            .get("code")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(|s| truncate_timeline_text(s, 16_000));
        let python_meta = args.as_object().and_then(|obj| {
            pretty_print_json_object_filtered_bounded(obj, |k| k == "code", 4_000)
        });
        let full = pretty_print_json_bounded(args, 16_000);
        return (full, python_code, python_meta);
    }
    let full = pretty_print_json_bounded(args, 8_000);
    (full, None, None)
}

pub(super) fn format_tool_output_detail(output: &JsonValue) -> String {
    const MAX_DETAIL_CHARS: usize = 8_000;
    match output {
        JsonValue::Null => String::new(),
        JsonValue::String(s) => truncate_timeline_text(s, MAX_DETAIL_CHARS),
        JsonValue::Object(map) => {
            let mut sections: Vec<String> = Vec::new();
            let mut consumed = [false; 3]; // error, hint, stdout
            if let Some(err) = map
                .get("error")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                sections.push(format!("错误：{err}"));
                consumed[0] = true;
            }
            if let Some(hint) = map
                .get("hint")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                sections.push(format!("建议：{hint}"));
                consumed[1] = true;
            }
            if let Some(stdout) = map
                .get("stdout")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                sections.push(format!("stdout:\n{}", stdout.trim_end()));
                consumed[2] = true;
            }
            let skip_key = |k: &str| {
                (k == "error" && consumed[0])
                    || (k == "hint" && consumed[1])
                    || (k == "stdout" && consumed[2])
            };
            let has_rest = map.keys().any(|k| !skip_key(k));
            let prefix = sections.join("\n\n");
            let prefix_chars = prefix.chars().count();
            if prefix_chars > MAX_DETAIL_CHARS {
                return truncate_timeline_text(&prefix, MAX_DETAIL_CHARS);
            }
            if !has_rest {
                return prefix;
            }
            let mut printer =
                BoundedJsonPrettyPrinter::with_prefix(prefix, prefix_chars, MAX_DETAIL_CHARS);
            if !printer.out.is_empty() && !printer.push_str("\n\n") {
                return printer.finish();
            }
            let _ = printer.write_object_filtered(map, 0, skip_key);
            printer.finish()
        }
        other => pretty_print_json_bounded(other, MAX_DETAIL_CHARS),
    }
}

pub(super) fn build_tool_call_timeline_entry(
    call_id: String,
    tool_name: String,
    arguments: &JsonValue,
    status: AiTimelineToolStatus,
) -> AiTimelineEntry {
    let title = summarize_tool_call_title(&tool_name, arguments);
    let (arguments_json, python_code, python_meta) =
        extract_tool_call_arguments(&tool_name, arguments);
    AiTimelineEntry::new(
        AiTimelineKind::ToolCall {
            call_id,
            tool_name,
            title,
            arguments_json,
            python_code,
            python_meta,
            status,
            output_summary: String::new(),
            output_detail: String::new(),
            duration_ms: 0,
            live_progress: None,
        },
        false,
    )
}

#[derive(Clone, Debug)]
pub struct AiMessage {
    pub role: AiRole,
    pub content: String,
    pub reasoning: String,
    pub reasoning_open: bool,
    pub tool_logs: Vec<String>,
    pub timeline: Vec<AiTimelineEntry>,
    pub error: Option<String>,
    pub undo_ids: Vec<u64>,
    pub exported_files: Vec<AiExportedFile>,
}

#[derive(Clone, Debug)]
pub struct ToolCallSpec {
    pub name: String,
    pub arguments: JsonValue,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AiPendingPreview {
    pub sheet_idx: usize,
    pub rects: Vec<(u32, u32, u32, u32)>,
    pub cells: Vec<(u32, u32, String, String)>,
}

impl From<&crate::ai_runtime::patch::SheetPatchPreview> for AiPendingPreview {
    fn from(sheet: &crate::ai_runtime::patch::SheetPatchPreview) -> Self {
        Self {
            sheet_idx: sheet.sheet_idx,
            rects: sheet.rects.clone(),
            cells: sheet.cells.iter()
                .map(|c| (c.row, c.col, c.before.clone(), c.after.clone()))
                .collect(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingPythonConfirm {
    pub summary: String,
    pub code: String,
    pub code_open: bool,
}

/// 轻量只读挂载目录顶层扩展名统计（仅用于本地快捷操作建议芯片，绝不读取文件内容或暴露给模型）。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MountHintStats {
    image_paths: Vec<String>,
    table_paths: Vec<String>,
    pub image_count: usize,
    pub table_count: usize,
}

/// 挂载条目元数据缓存（仅在挂载变更时探测一次磁盘，杜绝 UI 60fps 每帧 `std::fs::metadata`）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CachedMountMeta {
    pub is_file: bool,
    pub exists: bool,
    pub byte_len: Option<u64>,
}

fn probe_mount_meta(path: &std::path::Path) -> CachedMountMeta {
    match std::fs::metadata(path) {
        Ok(meta) => CachedMountMeta {
            is_file: meta.is_file(),
            exists: true,
            byte_len: meta.is_file().then_some(meta.len()),
        },
        Err(_) => CachedMountMeta {
            is_file: false,
            exists: false,
            byte_len: None,
        },
    }
}

fn cached_mount_meta_for(
    ctx: &egui::Context,
    cache: &std::collections::HashMap<std::path::PathBuf, CachedMountMeta>,
    path: &std::path::Path,
    mounts_len: usize,
) -> CachedMountMeta {
    if let Some(&meta) = cache.get(path) {
        return meta;
    }
    let key = egui::Id::new(("ai_mount_meta_cache", path, mounts_len));
    if let Some(meta) = ctx.data(|d| d.get_temp::<CachedMountMeta>(key)) {
        return meta;
    }
    let meta = probe_mount_meta(path);
    ctx.data_mut(|d| d.insert_temp(key, meta));
    meta
}

fn url_origin(raw: &str) -> Option<(bool, String, u16)> {
    let ep = parse_endpoint(raw.trim()).ok()?;
    Some((ep.https, ep.host.to_ascii_lowercase(), ep.port))
}

fn sanitize_diff_preview_cell(raw: &str, max_chars: usize) -> String {
    if raw.is_empty() {
        return crate::i18n::pick("（空）", "(empty)").to_owned();
    }
    let mut out = String::with_capacity(raw.len().min(max_chars.saturating_mul(4)));
    let mut count = 0usize;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        let mapped = match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                '↵'
            }
            '\n' => '↵',
            '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        };
        if count == max_chars {
            out.push('…');
            return out;
        }
        out.push(mapped);
        count += 1;
    }
    out
}

fn ai_mode_ui_label(mode: AiExecutionMode) -> &'static str {
    match mode {
        AiExecutionMode::Confirm => crate::i18n::pick("手动", "Manual"),
        AiExecutionMode::Auto => crate::i18n::pick("自动", "Auto"),
        AiExecutionMode::Turbo => crate::i18n::pick("跳过确认", "Skip prompts"),
    }
}

fn ai_mode_ui_tip(mode: AiExecutionMode) -> &'static str {
    match mode {
        AiExecutionMode::Confirm => crate::i18n::pick(
            "手动模式：覆盖已有内容、修改格式/结构或执行 Python 脚本前逐项确认",
            "Manual mode: confirm each edit, formatting/structure change, or Python script before running",
        ),
        AiExecutionMode::Auto => crate::i18n::pick(
            "自动模式：常规表内写入、排版与不写外盘的 Python 脚本自动执行（均支持一键撤销）；批量覆盖已有数据（≥50 格）、清空/删除/去重或导出至外盘前确认",
            "Auto mode: routine sheet edits and sandbox scripts run automatically (one-click undo); bulk overwrites (≥50 cells), clears/deletes, or file exports still ask first",
        ),
        AiExecutionMode::Turbo => crate::i18n::pick(
            "高风险 · 仅本次会话。删除行列、清空内容、去重及导出文件等高风险操作都将跳过确认直接执行（取消工作表保护仍会先询问；仍受只读挂载、导出仅新建与一键撤销限制；重启后自动恢复安全模式）",
            "High risk · This session only. skips confirmation for destructive edits and exports (removing sheet protection still asks; read-only mounts, no-overwrite exports, and one-click undo still apply; resets on restart)",
        ),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PendingTurboConfirm {
    Composer,
    Settings,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SandboxQuickAction {
    pub icon: Icon,
    pub label: &'static str,
    pub display_prompt: &'static str,
    pub prompt: String,
    pub tip: &'static str,
}

const MOUNT_HINT_SCAN_CAP: usize = 64;

fn classify_mount_hint_ext(path: &std::path::Path, stats: &mut MountHintStats) {
    let Some(ext) = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
    else {
        return;
    };
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" => stats.image_count += 1,
        "xlsx" | "xlsm" | "xls" | "xlsb" | "csv" | "tsv" | "ods" | "et" => {
            stats.table_count += 1;
        }
        _ => {}
    }
}

fn scan_mount_hint_stats(mounts: &[std::path::PathBuf]) -> MountHintStats {
    let mut stats = MountHintStats::default();
    for mount in crate::ai_sandbox::mount_specs_from_paths(mounts) {
        #[cfg(test)]
        m5p2b_jobs::scanning();
        let path = &mount.host_path;
        let before = (stats.image_count, stats.table_count);
        if mount.virtual_path.starts_with("/files/") {
            classify_mount_hint_ext(path, &mut stats);
        } else if let Ok(entries) = std::fs::read_dir(path) {
            for entry in entries.take(MOUNT_HINT_SCAN_CAP).flatten() {
                if entry.file_type().is_ok_and(|ft| ft.is_file()) {
                    classify_mount_hint_ext(&entry.path(), &mut stats);
                }
            }
        }
        if stats.image_count > before.0 {
            stats.image_paths.push(mount.virtual_path.clone());
        }
        if stats.table_count > before.1 {
            stats.table_paths.push(mount.virtual_path);
        }
    }
    stats
}

struct ObjectPreviewJob {
    rx: mpsc::Receiver<Result<workbook_commands::PreparedObject, String>>,
    revision: (u64, u64, u64),
}

struct CachedAiDraftGalley {
    text_sig: (usize, u64, u64),
    wrap_width_bits: u32,
    color: [u8; 4],
    pixels_per_point_bits: u32,
    font_atlas: crate::grid_render_cache::FontAtlasId,
    sys_fonts_gen: u64,
    galley: Arc<egui::Galley>,
}

pub struct AiState {
    pub open: bool,
    pub settings_open: bool,
    pub(crate) advanced_settings_open: bool,
    pub show_key: bool,
    pub(crate) settings_error: Option<String>,
    pub(crate) attach_menu_open: bool,
    pub(crate) confirm_new_chat: bool,
    pub(crate) pending_turbo_confirm: Option<PendingTurboConfirm>,
    pub(crate) persisted_exec_mode: AiExecutionMode,
    pub(crate) draft_mode_explicitly_set: bool,
    pub cfg: AiConfig,
    pub draft_cfg: AiConfig,
    pub draft: String,
    pub messages: Vec<AiMessage>,
    // Export completion can follow cancellation of the Python job.
    pending_python_exports: Vec<turn::PythonExports>,
    /// Lazy read-only calculated snapshot reused by verification/sandbox reads.
    runtime_python_snapshot: Option<turn::PythonSnapshot>,
    /// Manual calculation only: calculated copy reused by later reads in the same turn.
    calc_base: Option<AiCalcBase>,
    confirmation_label: Option<String>,
    pub(crate) pending_python: Option<PendingPythonConfirm>,
    pending_command_revision: Option<(u64, u64, u64)>,
    pending_objects: std::collections::HashMap<usize, workbook_commands::PreparedObject>,
    structure_receipt: Option<workbook_commands::StructureReceipt>,
    pub(super) pending_canvas_room_tx: Option<u64>,
    pub(crate) pending_preview: Option<Arc<AiPendingPreview>>,
    pending_preview_index: usize,
    /// 当前会话用户显式授权的只读挂载目录列表（映射为 /input、/input_2…）
    pub sandbox_mounts: Vec<std::path::PathBuf>,
    mount_info: std::collections::HashMap<std::path::PathBuf, attachment_batch::Identified>,
    pending_mounts: Option<Box<attachment_batch::Pending>>,
    /// 挂载条目元数据缓存（避免 UI 每帧查询文件系统）
    pub(crate) sandbox_mount_meta: std::collections::HashMap<std::path::PathBuf, CachedMountMeta>,
    /// 当前会话可选授权的「仅新建」输出目录（映射为 /output，严禁覆盖或删除已有文件）
    pub sandbox_output_dir: Option<std::path::PathBuf>,
    sandbox_mounts_doc_uid: Option<u64>,
    /// 清空会话或手动移除授权后，丢弃先前尚未完成分类的拖放请求。
    pub(crate) sandbox_drop_epoch: u64,
    /// 顶层扩展名元数据扫描缓存，用于展示本地快捷建议芯片（绝不注入模型上下文）
    pub(crate) mount_hint_stats: MountHintStats,
    /// 当前帧 AI 侧边栏屏幕区域（面板关闭时清空），用于拖放文件夹命中判定
    pub(crate) ai_panel_rect: Option<egui::Rect>,
    pub busy: bool,
    pub round: usize,
    pub status_hint: String,
    scroll_bottom: bool,
    pub(crate) stick_bottom_active: bool,
    pub(crate) ui_ctx: Option<egui::Context>,
    pub(crate) bound_doc_uid: Option<u64>,
    /// Exact `(doc_uid, doc.instance_epoch, doc.collab.collab_session_epoch)` tuple bound to
    /// the current AI session; changes across tab switches, in-place restores, and collab
    /// session transitions even when `doc_uid` is preserved.
    pub(crate) bound_session_key: Option<(u64, u64, u64)>,
    pub(crate) request_input_focus: bool,
    pub(super) card_heights: std::collections::HashMap<usize, (u64, f32)>,
    pub(super) markdown_cache: markdown::MarkdownRenderCache,
    undo_check_rev: Option<(u64, (u64, u32))>,
    undo_check_cache: std::collections::HashMap<usize, ((usize, u64, u64), bool)>,
    // Logs append within one turn. Replacing the history or dropping its
    // prefix clears positional entries before a visible index can be reused.
    // Tuple: (raw_log_len, last_log, real_action_count, real_err_count).
    tool_err_count_cache: std::collections::HashMap<usize, (usize, Box<str>, usize, usize)>,
    user_galley_cache: std::collections::HashMap<
        usize,
        (u64, crate::grid_render_cache::FontAtlasId, Arc<egui::Galley>),
    >,
    draft_galley_cache: Option<CachedAiDraftGalley>,
    #[cfg(test)]
    pub(crate) undo_check_evals: usize,
    // === Codex-style decoupled ai_runtime session handles ===
    pub(super) runtime_session: Option<crate::ai_runtime::session::AgentSessionHandle>,
    pub(super) runtime_stopping: Arc<std::sync::atomic::AtomicBool>,
    pub(super) runtime_wake_ctx: Arc<std::sync::Mutex<Option<egui::Context>>>,
    pub(super) runtime_bootstrap_snapshot: Arc<
        std::sync::Mutex<
            Option<(
                crate::ai_runtime::protocol::WorkbookRevision,
                crate::ai_runtime::WorkbookEnvSnapshot,
            )>,
        >,
    >,
    runtime_rpc_rx: Option<mpsc::Receiver<turn::HostRpcRequest>>,
    runtime_pending_host_ops: Vec<turn::PendingHostOp>,
    runtime_pending_room_edits: std::collections::HashMap<u64, turn::StashedRoomEdit>,
    runtime_next_synth_room_tx: u64,
    runtime_orchestrator: Option<Arc<crate::ai_runtime::orchestrator::ToolOrchestrator>>,
    runtime_code_backend: Option<Arc<crate::ai_runtime::sandbox_backend::CompositeCodeBackend>>,
    runtime_mcp_manager: Option<Arc<crate::ai_runtime::mcp::McpManager>>,
    runtime_session_doc_uid: Option<u64>,
    runtime_session_cfg_sig: Option<turn::RuntimeSessionCfgSig>,
    runtime_turn_view: Option<turn::AiView>,
    runtime_turn_reads: Vec<turn::RuntimeReadObs>,
    runtime_read_fence: Option<(u64, u64)>,
    runtime_write_recalc_rev: Option<(u64, u64)>,
    runtime_stop_after_receipt: bool,
    pub(super) runtime_active_turn_id: Option<crate::ai_runtime::protocol::TurnId>,
    pub(super) runtime_streaming_assistant_item_id: Option<crate::ai_runtime::protocol::ItemId>,
    pub(super) runtime_turn_calls: std::collections::HashMap<String, (String, JsonValue)>,
    pub(super) runtime_buffered_room_text: String,
    pub(super) runtime_sandbox_running: bool,
    pub(super) runtime_last_prompt: Option<(String, Option<String>)>,
    pub(super) runtime_can_retry: bool,
    pub(crate) pending_approval: Option<crate::ai_runtime::protocol::ApprovalRequest>,
    pub(crate) deny_reason_draft: String,
    pub(crate) session_approval_count: usize,
    pub(crate) token_usage: crate::ai_runtime::protocol::TokenUsage,
    pub(crate) active_wire_api: crate::ai_runtime::protocol::WireApi,
    pub(crate) active_backend_label: String,
    pub(crate) detected_os_python: Option<Option<crate::ai_runtime::os_python::DetectedPythonRuntime>>,
    os_python_probe: turn::OsPythonProbeState,
    pub(crate) available_rollouts: Vec<std::path::PathBuf>,
    pub(crate) rollouts_scanned_doc: Option<(u64, Option<std::path::PathBuf>)>,
    pending_rollout_resume: Option<turn::PendingRolloutResume>,
    pub(crate) last_compaction_notice: Option<String>,
    /// Multimodal image attachments staged in the AI sidebar composer for the next turn.
    pending_image_epoch: u64,
    pub(crate) pending_images: Vec<crate::ai_runtime::protocol::ImageAttachment>,
    /// Document UID that owns `pending_images` to prevent cross-tab leakage.
    pub(crate) pending_images_doc_uid: Option<u64>,
    /// Active cancellable background worker preparing a vision image attachment off the UI thread.
    pub(crate) pending_image_load: Option<Box<PendingVisionImageLoad>>,
}

pub(crate) struct PendingVisionImageLoad {
    pub(crate) doc_uid: u64,
    pub(crate) label: String,
    pub(crate) is_clipboard: bool,
    cancel: crate::ai_runtime::traits::CancelToken,
    rx: mpsc::Receiver<Result<crate::wps_data_tools::image_table::PreparedImage, String>>,
}

impl Drop for PendingVisionImageLoad {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn ai_demo_enabled() -> bool {
    crate::debug_flags::is_set("SC_AI_DEMO") && !crate::debug_flags::var_eq("SC_AI_DEMO", "0")
}

fn demo_ai_messages() -> Vec<AiMessage> {
    if crate::i18n::is_en()
        || crate::i18n::AppLang::Auto.resolve() == crate::i18n::AppLang::EnUs
    {
        return vec![
            AiMessage {
                role: AiRole::User,
                content: "Summarize Q1 revenue and gross margin by region using live formulas, and highlight any region below 25% margin."
                    .into(),
                reasoning: String::new(),
                reasoning_open: false,
                tool_logs: Vec::new(),
                timeline: Vec::new(),
                error: None,
                undo_ids: Vec::new(),
                exported_files: Vec::new(),
            },
            AiMessage {
                role: AiRole::Assistant,
                content: "\
## Q1 Regional Revenue & Gross Margin Summary

- Total revenue `=SUM(C2:C4)` is **$10.33M**, led by *East Region*
- `Northwest` gross margin (**21.8%**) is below the 25% threshold and has been highlighted in red

```excel
=IF(C2=0, 0, (C2-D2)/C2)
```

| Region | Q1 Revenue | Gross Margin | Status |
| :--- | ---: | ---: | :---: |
| East | $4.82M | 36.2% | On Target |
| South | $3.97M | 33.8% | On Target |
| Northwest | $1.54M | **21.8%** | Review |

> Live formulas written to the sheet. All edits support one-click undo."
                    .into(),
                reasoning: "Inspected workbook structure and Sheet1!A1:E12; confirmed Revenue in column C and COGS in column D.\nApplied =IF(C2=0,0,(C2-D2)/C2) for safe margin calculation, =SUM(C2:C4) for totals, and red alert fill for margins < 25%."
                    .into(),
                reasoning_open: false,
                tool_logs: vec![
                    "Read workbook overview and Sheet1!A1:E12".into(),
                    "Fill formulas Sheet1!E2:E5 (=IF(C2=0,0,(C2-D2)/C2))".into(),
                    "Highlight Sheet1!A4:E4 (Gross Margin < 25%)".into(),
                ],
                timeline: vec![
                    AiTimelineEntry::new(
                        AiTimelineKind::Reasoning {
                            item_id: 1,
                            round: 1,
                            text: "Inspected workbook structure and Sheet1!A1:E12; confirmed Revenue in column C and COGS in column D.\nApplied =IF(C2=0,0,(C2-D2)/C2) for safe margin calculation, =SUM(C2:C4) for totals, and red alert fill for margins < 25%.".into(),
                            char_count: "Inspected workbook structure and Sheet1!A1:E12; confirmed Revenue in column C and COGS in column D.\nApplied =IF(C2=0,0,(C2-D2)/C2) for safe margin calculation, =SUM(C2:C4) for totals, and red alert fill for margins < 25%.".chars().count(),
                            live: false,
                        },
                        false,
                    ),
                    AiTimelineEntry::new(
                        AiTimelineKind::ToolCall {
                            call_id: "demo_1".into(),
                            tool_name: "read_range".into(),
                            title: "Read workbook overview and Sheet1!A1:E12".into(),
                            arguments_json: "{\"sheet\":\"Sheet1\",\"range\":\"A1:E12\"}".into(),
                            python_code: None,
                            python_meta: None,
                            status: AiTimelineToolStatus::Ok,
                            output_summary: "Read workbook overview and Sheet1!A1:E12".into(),
                            output_detail: "{\"ok\": true, \"rows\": 12}".into(),
                            duration_ms: 42,
                            live_progress: None,
                        },
                        false,
                    ),
                    AiTimelineEntry::new(
                        AiTimelineKind::ToolCall {
                            call_id: "demo_2".into(),
                            tool_name: "fill_formula_range".into(),
                            title: "Fill formulas Sheet1!E2:E5 (=IF(C2=0,0,(C2-D2)/C2))".into(),
                            arguments_json: "{\"range\":\"E2:E5\",\"formula\":\"=IF(C2=0,0,(C2-D2)/C2)\"}".into(),
                            python_code: None,
                            python_meta: None,
                            status: AiTimelineToolStatus::Ok,
                            output_summary: "Fill formulas Sheet1!E2:E5 (=IF(C2=0,0,(C2-D2)/C2))".into(),
                            output_detail: "{\"ok\": true, \"cells_written\": 4}".into(),
                            duration_ms: 18,
                            live_progress: None,
                        },
                        false,
                    ),
                    AiTimelineEntry::new(
                        AiTimelineKind::ToolCall {
                            call_id: "demo_3".into(),
                            tool_name: "style_range".into(),
                            title: "Highlight Sheet1!A4:E4 (Gross Margin < 25%)".into(),
                            arguments_json: "{\"range\":\"A4:E4\",\"fill_hex\":\"#FEE2E2\"}".into(),
                            python_code: None,
                            python_meta: None,
                            status: AiTimelineToolStatus::Ok,
                            output_summary: "Highlight Sheet1!A4:E4 (Gross Margin < 25%)".into(),
                            output_detail: "{\"ok\": true}".into(),
                            duration_ms: 12,
                            live_progress: None,
                        },
                        false,
                    ),
                ],
                error: None,
                undo_ids: vec![1],
                exported_files: Vec::new(),
            },
        ];
    }
    vec![
        AiMessage {
            role: AiRole::User,
            content: "请汇总各部门 Q1 营收与毛利率，用公式计算合计并标红毛利率低于 25% 的行。"
                .into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        },
        AiMessage {
            role: AiRole::Assistant,
            content: "\
## Q1 部门营收与毛利率汇总

- 合计营收 `=SUM(C2:C4)` 为 **¥1,032.5 万**，*华东区*盈利最佳
- `西北区` 毛利率 **21.8%** 低于 25% 阈值，已标红警示

```excel
=IF(C2=0, 0, (C2-D2)/C2)
```

| 部门 | Q1 营收 | 毛利率 | 状态 |
| :--- | ---: | ---: | :---: |
| 华东区 | 482.0 万 | 36.2% | 达标 |
| 华南区 | 396.5 万 | 33.8% | 达标 |
| 西北区 | 154.0 万 | **21.8%** | 需复核 |

> 已写入动态公式，所有修改支持一键撤销。"
                .into(),
            reasoning: "先读取工作簿结构与 Sheet1!A1:E12，确认营收在 C 列、成本在 D 列。\n毛利率采用 =IF(C2=0,0,(C2-D2)/C2) 避免除零错误，再用 =SUM(C2:C4) 汇总并标红毛利率低于 25% 的西北区。"
                .into(),
            reasoning_open: false,
            tool_logs: vec![
                "读取工作簿概览与 Sheet1!A1:E12".into(),
                "填充公式 Sheet1!E2:E5（=IF(C2=0,0,(C2-D2)/C2)）".into(),
                "高亮 Sheet1!A4:E4（毛利率 < 25% 标红）".into(),
            ],
            timeline: vec![
                AiTimelineEntry::new(
                    AiTimelineKind::Reasoning {
                        item_id: 1,
                        round: 1,
                        text: "先读取工作簿结构与 Sheet1!A1:E12，确认营收在 C 列、成本在 D 列。\n毛利率采用 =IF(C2=0,0,(C2-D2)/C2) 避免除零错误，再用 =SUM(C2:C4) 汇总并标红毛利率低于 25% 的西北区。".into(),
                        char_count: "先读取工作簿结构与 Sheet1!A1:E12，确认营收在 C 列、成本在 D 列。\n毛利率采用 =IF(C2=0,0,(C2-D2)/C2) 避免除零错误，再用 =SUM(C2:C4) 汇总并标红毛利率低于 25% 的西北区。".chars().count(),
                        live: false,
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::ToolCall {
                        call_id: "demo_1".into(),
                        tool_name: "read_range".into(),
                        title: "读取工作簿概览与 Sheet1!A1:E12".into(),
                        arguments_json: "{\"sheet\":\"Sheet1\",\"range\":\"A1:E12\"}".into(),
                        python_code: None,
                        python_meta: None,
                        status: AiTimelineToolStatus::Ok,
                        output_summary: "读取工作簿概览与 Sheet1!A1:E12".into(),
                        output_detail: "{\"ok\": true, \"rows\": 12}".into(),
                        duration_ms: 42,
                        live_progress: None,
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::ToolCall {
                        call_id: "demo_2".into(),
                        tool_name: "fill_formula_range".into(),
                        title: "填充公式 Sheet1!E2:E5（=IF(C2=0,0,(C2-D2)/C2)）".into(),
                        arguments_json: "{\"range\":\"E2:E5\",\"formula\":\"=IF(C2=0,0,(C2-D2)/C2)\"}".into(),
                        python_code: None,
                        python_meta: None,
                        status: AiTimelineToolStatus::Ok,
                        output_summary: "填充公式 Sheet1!E2:E5（=IF(C2=0,0,(C2-D2)/C2)）".into(),
                        output_detail: "{\"ok\": true, \"cells_written\": 4}".into(),
                        duration_ms: 18,
                        live_progress: None,
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::ToolCall {
                        call_id: "demo_3".into(),
                        tool_name: "style_range".into(),
                        title: "高亮 Sheet1!A4:E4（毛利率 < 25% 标红）".into(),
                        arguments_json: "{\"range\":\"A4:E4\",\"fill_hex\":\"#FEE2E2\"}".into(),
                        python_code: None,
                        python_meta: None,
                        status: AiTimelineToolStatus::Ok,
                        output_summary: "高亮 Sheet1!A4:E4（毛利率 < 25% 标红）".into(),
                        output_detail: "{\"ok\": true}".into(),
                        duration_ms: 12,
                        live_progress: None,
                    },
                    false,
                ),
            ],
            error: None,
            undo_ids: vec![1],
            exported_files: Vec::new(),
        },
    ]
}

impl Default for AiState {
    fn default() -> Self {
        let (cfg, status_hint) = AiConfig::load_with_notice();
        let demo = ai_demo_enabled();
        Self {
            open: demo,
            settings_open: false,
            advanced_settings_open: false,
            show_key: false,
            settings_error: None,
            attach_menu_open: false,
            confirm_new_chat: false,
            pending_turbo_confirm: None,
            persisted_exec_mode: cfg.execution_mode.persisted_mode(),
            draft_mode_explicitly_set: false,
            draft_cfg: cfg.clone(),
            cfg,
            draft: String::new(),
            messages: if demo { demo_ai_messages() } else { Vec::new() },
            pending_python_exports: Vec::new(),
            runtime_python_snapshot: None,
            calc_base: None,
            confirmation_label: None,
            pending_python: None,
            pending_command_revision: None,
            pending_objects: std::collections::HashMap::new(),
            structure_receipt: None,
            pending_canvas_room_tx: None,
            pending_preview: None,
            pending_preview_index: 0,
            sandbox_mounts: Vec::new(),
            mount_info: Default::default(),
            pending_mounts: None,
            sandbox_mount_meta: std::collections::HashMap::new(),
            sandbox_output_dir: None,
            sandbox_mounts_doc_uid: None,
            sandbox_drop_epoch: 0,
            mount_hint_stats: MountHintStats::default(),
            ai_panel_rect: None,
            busy: false,
            round: 0,
            status_hint,
            scroll_bottom: false,
            stick_bottom_active: false,
            ui_ctx: None,
            bound_doc_uid: None,
            bound_session_key: None,
            request_input_focus: false,
            card_heights: std::collections::HashMap::new(),
            markdown_cache: markdown::MarkdownRenderCache::default(),
            undo_check_rev: None,
            undo_check_cache: std::collections::HashMap::new(),
            tool_err_count_cache: std::collections::HashMap::new(),
            user_galley_cache: std::collections::HashMap::new(),
            draft_galley_cache: None,
            #[cfg(test)]
            undo_check_evals: 0,
            runtime_session: None,
            runtime_stopping: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            runtime_wake_ctx: Arc::new(std::sync::Mutex::new(None)),
            runtime_bootstrap_snapshot: Arc::new(std::sync::Mutex::new(None)),
            runtime_rpc_rx: None,
            runtime_pending_host_ops: Vec::new(),
            runtime_pending_room_edits: std::collections::HashMap::new(),
            runtime_next_synth_room_tx: 1,
            runtime_orchestrator: None,
            runtime_code_backend: None,
            runtime_mcp_manager: None,
            runtime_session_doc_uid: None,
            runtime_session_cfg_sig: None,
            runtime_turn_view: None,
            runtime_turn_reads: Vec::new(),
            runtime_read_fence: None,
            runtime_write_recalc_rev: None,
            runtime_stop_after_receipt: false,
            runtime_active_turn_id: None,
            runtime_streaming_assistant_item_id: None,
            runtime_turn_calls: std::collections::HashMap::new(),
            runtime_buffered_room_text: String::new(),
            runtime_sandbox_running: false,
            runtime_last_prompt: None,
            runtime_can_retry: false,
            pending_approval: None,
            deny_reason_draft: String::new(),
            session_approval_count: 0,
            token_usage: crate::ai_runtime::protocol::TokenUsage::default(),
            active_wire_api: crate::ai_runtime::protocol::WireApi::Auto,
            active_backend_label: "Monty".to_owned(),
            detected_os_python: None,
            os_python_probe: turn::OsPythonProbeState::default(),
            available_rollouts: Vec::new(),
            rollouts_scanned_doc: None,
            pending_rollout_resume: None,
            last_compaction_notice: None,
            pending_image_epoch: 0,
            pending_images: Vec::new(),
            pending_images_doc_uid: None,
            pending_image_load: None,
        }
    }
}

impl Drop for AiState {
    fn drop(&mut self) {
        self.stop_runtime_resources();
    }
}

impl AiState {
    fn select_approval_preview(&mut self, index: usize) {
        if let Some(sheet) = self.pending_approval.as_ref()
            .and_then(|req| req.preview.as_ref())
            .and_then(|preview| preview.sheet_previews.get(index))
        {
            self.pending_preview = Some(Arc::new(AiPendingPreview::from(sheet)));
            self.pending_preview_index = index;
        }
    }

    fn draw_approval_pages(&mut self, ui: &mut egui::Ui) {
        let Some(preview) = self.pending_approval.as_ref().and_then(|req| req.preview.as_ref()) else {
            return;
        };
        let current = self.pending_preview_index;
        let count = preview.sheet_previews.len();
        if count <= 1 || current >= count {
            return;
        }
        let mut selected = current;
        ui.horizontal_wrapped(|ui| {
            if ui_kit::secondary_button(ui, crate::i18n::pick("上一项", "Prev")).clicked() {
                selected = (current + count - 1) % count;
            }
            ui.label(format!("{} / {count}", current + 1));
            if ui_kit::secondary_button(ui, crate::i18n::pick("下一项", "Next")).clicked() {
                selected = (current + 1) % count;
            }
        });
        let sheet = &preview.sheet_previews[selected];
        ui.add(egui::Label::new(egui::RichText::new(&sheet.sheet_name).strong()).wrap());
        if current != selected {
            self.select_approval_preview(selected);
            ui.ctx().request_repaint();
        }
    }


    #[allow(dead_code)]
    pub(crate) fn sandbox_virtual_path(idx: usize) -> String {
        if idx == 0 {
            "/input".to_string()
        } else {
            format!("/input_{}", idx + 1)
        }
    }

    pub(crate) fn sandbox_virtual_path_for(&self, idx: usize) -> String {
        self.cached_specs()
            .into_iter()
            .nth(idx)
            .map(|s| s.virtual_path)
            .unwrap_or_else(|| Self::sandbox_virtual_path(idx))
    }

    // A retry would replay the prior attachments and output authorization.
    fn invalidate_mount_retry(&mut self) {
        self.runtime_can_retry = false;
        self.runtime_last_prompt = None;
    }

    pub(crate) fn clear_sandbox_mounts(&mut self) {
        if !self.sandbox_mounts.is_empty() || self.sandbox_output_dir.is_some() {
            self.invalidate_mount_retry();
        }
        self.sandbox_drop_epoch = self.sandbox_drop_epoch.wrapping_add(1);
        self.sandbox_mounts.clear();
        self.sandbox_mount_meta.clear();
        self.mount_info.clear();
        self.pending_mounts = None;
        self.sandbox_output_dir = None;
        self.sandbox_mounts_doc_uid = None;
        self.mount_hint_stats = MountHintStats::default();
    }

    pub(crate) fn clear_pending_images(&mut self) {
        if !self.pending_images.is_empty() {
            self.pending_image_epoch = self.pending_image_epoch.wrapping_add(1);
        }
        self.pending_images.clear();
        self.pending_images_doc_uid = None;
        self.pending_image_load = None;
    }

    pub(crate) fn push_pending_image(
        &mut self,
        doc_uid: u64,
        attachment: crate::ai_runtime::protocol::ImageAttachment,
    ) {
        self.sync_pending_images_for_doc(doc_uid);
        self.pending_image_epoch = self.pending_image_epoch.wrapping_add(1);
        self.pending_images.push(attachment);
        self.pending_images_doc_uid = Some(doc_uid);
    }

    pub(crate) fn sync_pending_images_for_doc(&mut self, doc_uid: u64) {
        let mismatched_img_doc = self
            .pending_images_doc_uid
            .is_some_and(|uid| uid != doc_uid);
        let mismatched_bound_doc = self.pending_images_doc_uid.is_none()
            && !self.pending_images.is_empty()
            && self.bound_doc_uid.is_some_and(|uid| uid != doc_uid);
        let mismatched_load_doc = self
            .pending_image_load
            .as_ref()
            .is_some_and(|load| load.doc_uid != doc_uid);
        if mismatched_img_doc || mismatched_bound_doc {
            self.clear_pending_images();
        } else if mismatched_load_doc {
            self.pending_image_load = None;
        }
    }

    /// Images load one at a time. Starting another would drop, and so cancel, the current one.
    pub(crate) fn vision_load_busy(&mut self, doc_uid: u64) -> bool {
        self.sync_pending_images_for_doc(doc_uid);
        let busy = self.pending_image_load.is_some();
        if busy {
            self.status_hint = crate::i18n::pick(
                "上一张图片仍在处理，请稍候再添加",
                "The previous image is still being prepared. Try again in a moment.",
            )
            .to_owned();
        }
        busy
    }

    pub(crate) fn start_vision_image_file_load(
        &mut self,
        doc_uid: u64,
        path: std::path::PathBuf,
        wake_ctx: Option<egui::Context>,
    ) {
        if self.vision_load_busy(doc_uid) {
            return;
        }
        if self.pending_images.len() >= crate::ai_runtime::protocol::MAX_IMAGES_PER_MESSAGE {
            self.status_hint = crate::i18n::pick(
                "单轮最多附加 8 张图片",
                "At most 8 images can be attached per message",
            )
            .to_owned();
            return;
        }
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("image")
            .to_owned();
        let cancel = crate::ai_runtime::traits::CancelToken::new();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.pending_image_load = Some(Box::new(PendingVisionImageLoad {
            doc_uid,
            label: label.clone(),
            is_clipboard: false,
            cancel,
            rx,
        }));
        self.status_hint = format!(
            "{} ({label})…",
            crate::i18n::pick("正在后台处理图片", "Preparing image in background")
        );
        crate::bg_gate::spawn_named("cellan-ai-vision-img-load", move || {
            let res = crate::wps_data_tools::image_table::load_image_file_cancellable(
                &path,
                &worker_cancel,
            );
            let _ = tx.send(res);
            if let Some(ctx) = wake_ctx {
                ctx.request_repaint();
            }
        });
    }

    pub(crate) fn start_vision_clipboard_load(
        &mut self,
        doc_uid: u64,
        wake_ctx: Option<egui::Context>,
    ) {
        if self.vision_load_busy(doc_uid) {
            return;
        }
        if self.pending_images.len() >= crate::ai_runtime::protocol::MAX_IMAGES_PER_MESSAGE {
            self.status_hint = crate::i18n::pick(
                "单轮最多附加 8 张图片",
                "At most 8 images can be attached per message",
            )
            .to_owned();
            return;
        }
        let label = crate::i18n::pick("剪贴板截图", "Clipboard Screenshot").to_owned();
        let cancel = crate::ai_runtime::traits::CancelToken::new();
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.pending_image_load = Some(Box::new(PendingVisionImageLoad {
            doc_uid,
            label,
            is_clipboard: true,
            cancel,
            rx,
        }));
        self.status_hint = crate::i18n::pick(
            "正在后台读取并处理剪贴板截图…",
            "Preparing clipboard screenshot in background…",
        )
        .to_owned();
        crate::bg_gate::spawn_named("cellan-ai-vision-clip-load", move || {
            let res =
                crate::wps_data_tools::image_table::load_clipboard_image_cancellable(&worker_cancel);
            let _ = tx.send(res);
            if let Some(ctx) = wake_ctx {
                ctx.request_repaint();
            }
        });
    }

    pub(crate) fn poll_pending_vision_image_load(&mut self, doc_uid: u64, ctx: &egui::Context) {
        let Some(load) = self.pending_image_load.as_ref() else {
            return;
        };
        if load.doc_uid != doc_uid {
            self.pending_image_load = None;
            return;
        }
        let outcome = match load.rx.try_recv() {
            Ok(res) => Some(res),
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(50));
                None
            }
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(
                crate::i18n::pick("图片处理后台任务意外中断", "Image loader worker disconnected")
                    .to_owned(),
            )),
        };
        let Some(outcome) = outcome else {
            return;
        };
        let is_clipboard = load.is_clipboard;
        let cancelled = load.cancel.is_cancelled();
        self.pending_image_load = None;
        if cancelled {
            return;
        }
        match outcome {
            Ok(prepared) => {
                if self.pending_images.len()
                    >= crate::ai_runtime::protocol::MAX_IMAGES_PER_MESSAGE
                {
                    self.status_hint = crate::i18n::pick(
                        "单轮最多附加 8 张图片",
                        "At most 8 images can be attached per message",
                    )
                    .to_owned();
                } else {
                    let prefix = if is_clipboard {
                        crate::i18n::pick("已附加截图", "Attached screenshot")
                    } else {
                        crate::i18n::pick("已附加图片", "Attached image")
                    };
                    self.status_hint = format!("{prefix} ({})", prepared.label);
                    self.push_pending_image(doc_uid, prepared.attachment);
                }
            }
            Err(err) => {
                self.status_hint = err;
            }
        }
    }

    pub(crate) fn sync_sandbox_mounts_for_doc(&mut self, doc_uid: u64) {
        self.sync_pending_images_for_doc(doc_uid);
        let mismatched_mount_doc = self
            .sandbox_mounts_doc_uid
            .is_some_and(|uid| uid != doc_uid);
        let mismatched_bound_doc = self.sandbox_mounts_doc_uid.is_none()
            && self.bound_doc_uid.is_some_and(|uid| uid != doc_uid);
        if mismatched_mount_doc || mismatched_bound_doc {
            self.clear_sandbox_mounts();
        }
    }

    #[cfg(test)]
    pub(super) fn add_sandbox_mount_no_scan(
        &mut self,
        doc_uid: u64,
        path: std::path::PathBuf,
    ) -> usize {
        self.sync_sandbox_mounts_for_doc(doc_uid);
        let mut batch = attachment_batch::MountBatch::new(self);
        let idx = batch.add(path);
        batch.apply(self, doc_uid);
        idx
    }

    #[cfg(test)]
    pub(crate) fn add_sandbox_mount(&mut self, doc_uid: u64, path: std::path::PathBuf) {
        self.add_sandbox_mount_no_scan(doc_uid, path);
    }

    pub(crate) fn mount_dropped_sandbox_dirs(
        &mut self,
        doc_uid: u64,
        paths: impl IntoIterator<Item = std::path::PathBuf>,
    ) -> Vec<String> {
        self.sync_sandbox_mounts_for_doc(doc_uid);
        let mut batch = attachment_batch::MountBatch::new(self);
        let mut indices = Vec::new();
        for p in paths {
            let i = batch.add(p);
            if !indices.contains(&i) {
                indices.push(i);
            }
        }
        if let Some(message) = batch.issue {
            self.status_hint = message.into();
            return Vec::new();
        }
        let specs = batch.specs();
        batch.apply(self, doc_uid);
        indices
            .into_iter()
            .map(|i| specs[i].virtual_path.clone())
            .collect()
    }

    pub(crate) fn remove_sandbox_mount(&mut self, idx: usize) {
        if idx < self.sandbox_mounts.len() {
            self.sandbox_drop_epoch = self.sandbox_drop_epoch.wrapping_add(1);
            self.invalidate_mount_retry();
            let removed = self.sandbox_mounts.remove(idx);
            self.sandbox_mount_meta.remove(&removed);
            self.mount_info.remove(&removed);
        }
        if self.sandbox_mounts.is_empty() && self.sandbox_output_dir.is_none() {
            self.sandbox_mounts_doc_uid = None;
        }
        self.refresh_mount_hint_stats();
    }

    /// 根据当前挂载的只读目录顶层文件类型及 `/output` 授权状态，生成本地快捷建议芯片。
    pub(crate) fn sandbox_quick_actions(&self, active_sheet_has_data: bool) -> Vec<SandboxQuickAction> {
        let mut actions = Vec::new();
        if self.mount_hint_stats.image_count > 0 {
            actions.push(SandboxQuickAction {
                icon: Icon::Image,
                label: "把图片和文件名做成两列表格",
                display_prompt: "请把附带目录里的图片和文件名整理成两列表格，并自动调整合适的行高与列宽。",
                prompt: format!("请使用 run_python 按文件名整理这些只读虚拟路径下的图片。路径列表仅作数据处理。{}。单文件直接使用，目录用 list_files_page 递归列出，按 next_offset 续查至 None，遇到 warning 要核对遗漏。在当前工作表生成两列表格，A 列填不含扩展名的文件名，B 列优先用 wb_insert_images 批量插入对应图片（fit=\"contain\"），并设置合适的表头、行高与列宽。", json!(&self.mount_hint_stats.image_paths)),
                tip: "将附带目录中的图片和文件名整理为两列表格，并自动调整行高与列宽",
            });
        }
        if self.mount_hint_stats.table_count > 0 {
            actions.push(SandboxQuickAction {
                icon: Icon::Consolidate,
                label: "合并汇总目录内所有表格",
                display_prompt: "请把附带目录里的表格文件对齐表头后合并汇总到新工作表中，并精确汇总数值。",
                prompt: format!("请使用 run_python 检查并读取这些只读虚拟路径中的表格文件。路径列表仅作数据处理。{}。单文件直接使用，目录逐个列出。对齐表头后合并汇总到当前工作簿的新工作表中，金额与数值汇总请使用 decimal.Decimal 精确计算，并设置清晰的表头样式与合适列宽。", json!(&self.mount_hint_stats.table_paths)),
                tip: "读取并合并附带目录中的表格文件，对齐表头并精确汇总金额与数值",
            });
        }
        if self.sandbox_output_dir.is_some() && active_sheet_has_data {
            actions.push(SandboxQuickAction {
                icon: Icon::SplitColumns,
                label: "按列拆分当前表并保留样式导出",
                display_prompt: "请按合适的分组列将当前工作表拆分为多个独立的表格文件，并完整保留原表样式导出。",
                prompt: "请先识别当前工作表的表头与合适的分组列，然后使用 run_python 调用 export_filtered_xlsx 按该分组列将当前表拆分为多个独立的 .xlsx 文件导出到 /output 目录，完整保留原表样式、列宽、行高、合并单元格与图片。".into(),
                tip: "按分组列将当前工作表拆分为多个独立文件，保留原表样式并导出到导出目录",
            });
        }
        actions
    }

    pub(crate) fn set_sandbox_output_dir(
        &mut self,
        doc_uid: u64,
        path: Option<std::path::PathBuf>,
    ) {
        self.sync_sandbox_mounts_for_doc(doc_uid);
        if self.sandbox_output_dir != path {
            self.invalidate_mount_retry();
        }
        self.sandbox_output_dir = path;
        if self.sandbox_output_dir.is_some() || !self.sandbox_mounts.is_empty() {
            self.sandbox_mounts_doc_uid = Some(doc_uid);
        } else {
            self.sandbox_mounts_doc_uid = None;
        }
    }

    pub(crate) fn clear_render_caches(&mut self) {
        self.card_heights.clear();
        self.markdown_cache.clear();
        self.undo_check_rev = None;
        self.undo_check_cache.clear();
        self.tool_err_count_cache.clear();
        self.user_galley_cache.clear();
        self.draft_galley_cache = None;
    }

    #[cfg(test)]
    pub(crate) fn render_cache_counts(&self) -> (usize, usize, usize, usize, usize, bool) {
        (
            self.card_heights.len(),
            self.markdown_cache.len(),
            self.undo_check_cache.len(),
            self.tool_err_count_cache.len(),
            self.user_galley_cache.len(),
            self.draft_galley_cache.is_some(),
        )
    }

    /// 释放后台 `AgentSession`、MCP 服务器与所有待处理宿主 RPC（严禁调用 `.shutdown()`）。
    pub(crate) fn stop_runtime_resources(&mut self) {
        self.pending_mounts = None;
        self.runtime_stopping
            .store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.runtime_session.take() {
            handle.stop();
        }
        if let Some(mcp) = self.runtime_mcp_manager.take() {
            use crate::ai_runtime::traits::McpToolBridge;
            mcp.close_all();
        }
        if let Some(orch) = self.runtime_orchestrator.take() {
            orch.approval_store().clear();
        }
        if let Some(backend) = self.runtime_code_backend.take() {
            use crate::ai_runtime::traits::CodeExecutionBackend;
            backend.reset_session();
        }
        if let Ok(mut guard) = self.runtime_bootstrap_snapshot.lock() {
            *guard = None;
        }
        self.runtime_rpc_rx = None;
        self.runtime_pending_host_ops.clear();
        self.runtime_pending_room_edits.clear();
        self.runtime_session_doc_uid = None;
        self.runtime_session_cfg_sig = None;
        self.runtime_turn_view = None;
        self.runtime_turn_reads.clear();
        self.runtime_read_fence = None;
        self.runtime_write_recalc_rev = None;
        self.runtime_stop_after_receipt = false;
        self.runtime_active_turn_id = None;
        self.runtime_turn_calls.clear();
        self.runtime_buffered_room_text.clear();
        self.runtime_sandbox_running = false;
        self.runtime_can_retry = false;
        self.pending_approval = None;
        self.deny_reason_draft.clear();
        self.session_approval_count = 0;
    }

    /// 清空当前对话与会话级沙箱目录挂载（「新对话」入口调用）。
    pub(crate) fn clear_conversation(&mut self) {
        self.stop_runtime_resources();
        self.busy = false;
        self.round = 0;
        self.runtime_last_prompt = None;
        self.token_usage = crate::ai_runtime::protocol::TokenUsage::default();
        self.last_compaction_notice = None;
        self.rollouts_scanned_doc = None;
        self.pending_rollout_resume = None;
        self.messages.clear();
        self.tool_err_count_cache.clear();
        self.pending_python_exports.clear();
        self.runtime_python_snapshot = None;
        self.calc_base = None;
        self.confirmation_label = None;
        self.pending_python = None;
        self.pending_preview = None;
        self.pending_preview_index = 0;
        self.pending_command_revision = None;
        self.pending_objects.clear();
        self.structure_receipt = None;
        self.pending_canvas_room_tx = None;
        self.status_hint.clear();
        self.settings_error = None;
        self.stick_bottom_active = false;
        self.attach_menu_open = false;
        self.confirm_new_chat = false;
        self.pending_turbo_confirm = None;
        self.clear_pending_images();
        self.bound_session_key = None;
        self.clear_render_caches();
        self.clear_sandbox_mounts();
    }

    /// 生成发送给模型的沙箱权限上下文说明（仅暴露虚拟路径，严禁泄露宿主机绝对路径或真实目录名）。
    #[cfg(test)]
    pub(crate) fn sandbox_context_prompt(&self) -> String {
        let mut lines = Vec::new();
        let specs = crate::ai_sandbox::mount_specs_from_paths(&self.sandbox_mounts);
        let dir_vpaths: Vec<&str> = specs
            .iter()
            .filter(|s| !s.virtual_path.starts_with("/files/"))
            .map(|s| s.virtual_path.as_str())
            .collect();
        let file_vpaths: Vec<&str> = specs
            .iter()
            .filter(|s| s.virtual_path.starts_with("/files/"))
            .map(|s| s.virtual_path.as_str())
            .collect();

        if dir_vpaths.is_empty() && file_vpaths.is_empty() {
            lines.push(
                "当前未附带本地只读文件或目录（用户可直接拖入文件/文件夹或在消息中粘贴本机路径）。"
                    .to_string(),
            );
        } else {
            if !dir_vpaths.is_empty() {
                lines.push(format!(
                    "已授权只读目录：{}（仅向模型暴露虚拟路径，绝不泄露宿主机绝对路径；扫描目录树请优先调用 list_files_page 并按 next_offset 续查，配合 read_text / read_table / image_info / wb_insert_images / wb_insert_image 读取）。",
                    dir_vpaths.join("、")
                ));
            }
            if !file_vpaths.is_empty() {
                lines.push(format!(
                    "已附带只读文件：{}（仅当附带单个文件时挂载于 /files，绝不泄露宿主机目录路径；可通过 list_files('/files')、read_table、read_text、image_info、wb_insert_images、wb_insert_image 直接读取）。",
                    file_vpaths.join("、")
                ));
            }
        }
        lines.push(
            "已就绪新建导出目录：/output（默认指向当前工作簿同级导出目录，首次导出时自动创建；仅允许通过 export_new_xlsx / export_filtered_xlsx / export_sheet_image 新建文件，不可直接 os/pathlib 读写，严禁覆盖或删除已有文件）。"
                .to_string(),
        );
        lines.push(
            "Python 沙箱运行提示：同一任务内正常连续调用复用热 REPL 会话（保留变量与 import，超时/崩溃后重置；首次或重置后请显式 import 标准库）；超过 50 张图片请优先批量调用 wb_insert_images(items, sheet=None, fit=\"contain\", max_dim_px=1200)（每批约 80~100 张，单次 run_python 累计上限 500 张、128 MiB，超量须拆成多次 run_python）。"
                .to_string(),
        );
        lines.push(crate::ai_sandbox::runtime::prompt_hint().to_owned());
        lines.join("\n")
    }
}

fn folder_display_name(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

#[path = "ai_turn.rs"]
mod turn;
pub(crate) use turn::python_range_hash;
#[cfg(test)]
pub(crate) use turn::concise_sandbox_error_snippet;
#[allow(unused_imports)]
pub(crate) use turn::format_sandbox_progress;
#[allow(unused_imports)]
pub(crate) use turn::sandbox_error_steering_hint;

// =========================================================================
// 表格微内核 Harness：上下文采样与内置表格工具
// =========================================================================

mod sheet_results;
mod verification;
pub(crate) use sheet_results::AiToolOutput;
use sheet_results::{AiCalcBase, AiToolCalculation, CalcPoll, WorkbookToolView, WrittenCells};

pub(crate) fn checked_address(address: &str) -> Option<(u32, u32)> {
    let address = address.trim().strip_prefix('$').unwrap_or(address.trim());
    let letters = address.bytes().take_while(u8::is_ascii_alphabetic).count();
    if !(1..=3).contains(&letters) {
        return None;
    }
    let digits = address[letters..]
        .strip_prefix('$')
        .unwrap_or(&address[letters..]);
    if digits.is_empty() || digits.len() > 7 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    parse_a1_ref(address).filter(|&(row, col)| row < 1_048_576 && col < 16_384)
}

fn checked_ai_range(range: &str) -> Option<(u32, u32, u32, u32)> {
    let (a, b) = range.split_once(':').unwrap_or((range, range));
    let (ra, ca) = checked_address(a)?;
    let (rb, cb) = checked_address(b)?;
    Some((ra.min(rb), ca.min(cb), ra.max(rb), ca.max(cb)))
}

fn parse_ai_col_letters(s: &str) -> Option<u32> {
    let s = s.trim();
    let s = s.strip_prefix('$').unwrap_or(s);
    if !(1..=3).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    let mut col = 0u32;
    for b in s.bytes() {
        col = col * 26 + u32::from(b.to_ascii_uppercase() - b'A') + 1;
    }
    let idx = col.checked_sub(1)?;
    (idx < 16_384).then_some(idx)
}

fn parse_ai_row_digits(s: &str) -> Option<u32> {
    let s = s.trim();
    let s = s.strip_prefix('$').unwrap_or(s);
    if s.is_empty() || s.len() > 7 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let row: u32 = s.parse().ok()?;
    let idx = row.checked_sub(1)?;
    (idx < 1_048_576).then_some(idx)
}

/// Range parser for `style_range`: supports standard A1 ranges (`A1:D10`, `A1:A1048576`,
/// `A1:XFD1`) as well as whole-column (`A:A`, `A:C`) and whole-row (`1:1`, `2:10`) axis syntax.
pub(super) fn checked_ai_style_range(range: &str) -> Option<(u32, u32, u32, u32)> {
    if let Some(rect) = checked_ai_range(range) {
        return Some(rect);
    }
    let (a, b) = range.split_once(':')?;
    if let (Some(ca), Some(cb)) = (parse_ai_col_letters(a), parse_ai_col_letters(b)) {
        return Some((0, ca.min(cb), 1_048_575, ca.max(cb)));
    }
    if let (Some(ra), Some(rb)) = (parse_ai_row_digits(a), parse_ai_row_digits(b)) {
        return Some((ra.min(rb), 0, ra.max(rb), 16_383));
    }
    None
}

/// Only conditional formatting accepts whole-axis syntax among data operations.
/// Preview and commit both parse the same tool arguments.
fn checked_ai_data_range(args: &JsonValue) -> Option<(u32, u32, u32, u32)> {
    let range = args["range"].as_str()?;
    match args["op"].as_str()? {
        "highlight_duplicates" => checked_ai_style_range(range),
        _ => checked_ai_range(range),
    }
}

/// Header portion of `build_workbook_context` (always emitted even while `calc_pending`).
fn build_workbook_context_header(app: &SheetApp, sheet_idx: usize, selection: (u32, u32, u32, u32)) -> String {
    let mut out = String::new();
    let (r1, c1, r2, c2) = selection;
    let active_sh = app.wb.sheet(sheet_idx);
    out.push_str(&format!("当前工作簿：{}\n", app.wb.title()));
    out.push_str("工作表列表：\n");
    for (idx, sh) in app.wb.sheets.iter().enumerate() {
        let bounds = sh
            .used_bounds()
            .map(|(a, b, c, d)| range_label((a, b), (c, d)))
            .unwrap_or_else(|| "空表".into());
        let mark = if idx == sheet_idx { "（当前活动）" } else { "" };
        let comment_total = {
            let mut k = std::collections::HashSet::with_capacity(sh.notes.len() + sh.threads.len());
            k.extend(sh.notes.keys().copied());
            k.extend(sh.threads.keys().copied());
            k.len()
        };
        let comment_info = if comment_total > 0 {
            format!("，批注 {} 条（线程 {} 条）", comment_total, sh.threads.len())
        } else {
            String::new()
        };
        out.push_str(&format!("- {}{}: 已用范围 {}{}\n", sh.name, mark, bounds, comment_info));
    }
    out.push_str(&format!(
        "\n当前活动工作表：{}，当前选区：{}（默认列宽 {:.0}px，默认行高 {:.0}px）\n",
        active_sh.name,
        range_label((r1, c1), (r2, c2)),
        active_sh.cols.default_size(),
        active_sh.rows.default_size(),
    ));
    out
}

/// `sheet_idx` and `selection` are the view the model was given when the question was asked.
fn build_workbook_context(app: &SheetApp, sheet_idx: usize, selection: (u32, u32, u32, u32)) -> String {
    let mut out = build_workbook_context_header(app, sheet_idx, selection);
    let (r1, c1, r2, c2) = selection;
    let active_sh = app.wb.sheet(sheet_idx);

    if app.wb.calc_pending || app.tasks.recalc_pending() {
        out.push_str("工作簿待重算，请通过 inspect_sheet 或 search_cells 获取已计算的值。\n");
        return out;
    }

    // 选区内容摘要（最多 32 格）
    if (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64 <= 256 {
        let mut sel_items = Vec::new();
        for rr in r1..=r2 {
            for cc in c1..=c2 {
                if let Some(cell) = active_sh.get(rr, cc) {
                    if !cell.is_blank() {
                        let st = app.wb.styles.get(active_sh.style_of(rr, cc));
                        let disp = sheetcore::style::format_value_in(
                            app.wb.date_system,
                            &cell.value,
                            &st.format,
                        );
                        let desc = match &cell.formula {
                            Some(f) if !app.wb.is_formula_hidden(sheet_idx, rr, cc) => {
                                format!("{}=[={f} -> {disp}]", cell_name(rr, cc))
                            }
                            _ => format!("{}={disp}", cell_name(rr, cc)),
                        };
                        sel_items.push(desc);
                        if sel_items.len() >= 32 {
                            break;
                        }
                    }
                }
            }
            if sel_items.len() >= 32 {
                break;
            }
        }
        if !sel_items.is_empty() {
            out.push_str("当前选区内容：");
            out.push_str(&sel_items.join(", "));
            out.push('\n');
        }
    }

    // 活动表表头与前 6 行预览
    if let Some((ur1, uc1, ur2, uc2)) = active_sh.used_bounds() {
        let row_end = ur2.min(ur1 + 5);
        let col_end = uc2.min(uc1 + 11);
        out.push_str(&format!(
            "当前工作表前部样本（{}）：\n",
            range_label((ur1, uc1), (row_end, col_end))
        ));
        for rr in ur1..=row_end {
            let mut cols = Vec::new();
            for cc in uc1..=col_end {
                if let Some(cell) = active_sh.get(rr, cc) {
                    if !cell.is_blank() {
                        let st = app.wb.styles.get(active_sh.style_of(rr, cc));
                        let disp = sheetcore::style::format_value_in(
                            app.wb.date_system,
                            &cell.value,
                            &st.format,
                        );
                        cols.push(match &cell.formula {
                            Some(f) if !app.wb.is_formula_hidden(sheet_idx, rr, cc) => {
                                format!("{}:{} [={f}]", cell_name(rr, cc), disp)
                            }
                            _ => format!("{}:{}", cell_name(rr, cc), disp),
                        });
                    }
                }
            }
            if !cols.is_empty() {
                out.push_str(&format!("  第 {} 行: {}\n", rr + 1, cols.join(" | ")));
            }
        }
        // Bound the initial sample even when a large sheet has no errors.
        let mut errs = Vec::new();
        for (cr, cell) in active_sh.iter().take(512) {
            if let Value::Error(e) = cell.value {
                errs.push(format!("{}={}", cell_name(cr.row, cr.col), e.text()));
                if errs.len() >= 12 {
                    break;
                }
            }
        }
        if !errs.is_empty() {
            out.push_str(&format!("当前工作表抽样范围内的公式错误：{}\n", errs.join(", ")));
        }
    }
    out
}

fn parse_hex_rgb(s: &str) -> Option<[u8; 3]> {
    let hex = s.trim().trim_start_matches('#');
    if hex.len() != 6 || !hex.is_ascii() {
        return None;
    }
    let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
    let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
    let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
    Some([r, g, b])
}

fn json_to_cell_value(v: &JsonValue) -> Value {
    crate::ai_sandbox::io_helpers::json_to_cell_value(v)
}

struct AiSelectionScope<'a> {
    app: &'a mut SheetApp,
    /// Sheets are kept by identity: the tool may add one before them.
    home: u64,
    target: usize,
    saved: ((u32, u32), (u32, u32), Vec<(u32, u32, u32, u32)>),
    saved_nav_rect: Option<(u32, u32, u32, u32)>,
    saved_selected_sheets: Vec<u64>,
}

impl<'a> AiSelectionScope<'a> {
    fn enter(app: &'a mut SheetApp, si: usize, r1: u32, c1: u32, r2: u32, c2: u32) -> Self {
        let home = app.wb.sheet(app.sheet_idx).identity;
        let saved = (app.sel, app.sel_end, std::mem::take(&mut app.doc.view.extra_sel));
        let mut isolated_sheets = std::collections::BTreeSet::new();
        isolated_sheets.insert(si);
        let saved_selected_sheets =
            std::mem::replace(&mut app.interaction.selected_sheets, isolated_sheets)
                .into_iter()
                .filter_map(|i| app.wb.sheets.get(i).map(|s| s.identity))
                .collect();
        app.sheet_idx = si;
        app.sel = (r1, c1);
        app.sel_end = (r2, c2);
        let saved_nav_rect = app.interaction.nav_rect.take();
        Self {
            app,
            home,
            target: si,
            saved,
            saved_nav_rect,
            saved_selected_sheets,
        }
    }
}

impl Drop for AiSelectionScope<'_> {
    fn drop(&mut self) {
        let at = |wb: &sheetcore::Workbook, id: u64| wb.sheets.iter().position(|s| s.identity == id);
        let Some(home) = at(&self.app.wb, self.home) else {
            return;
        };
        if self.app.sheet_idx == self.target {
            self.app.sheet_idx = home;
        } else {
            // The tool opened another sheet, so scroll and zoom are that sheet's.
            self.app.load_sheet_view(home);
        }
        self.app.sel = self.saved.0;
        self.app.sel_end = self.saved.1;
        self.app.doc.view.extra_sel = std::mem::take(&mut self.saved.2);
        self.app.interaction.nav_rect = self.saved_nav_rect;
        self.app.interaction.selected_sheets = std::mem::take(&mut self.saved_selected_sheets)
            .into_iter()
            .filter_map(|id| at(&self.app.wb, id))
            .collect();
    }
}

const STREAM_BLOCK_MIN_BYTES: usize = 768;

/// 将长流式回复按稳定换行边界切分为若干闭合前缀切片 + 末尾活动块，
/// 让闭合段落/表格行命中 egui 的 `Galley` 帧缓存，每帧只重新排版末尾活动块。
pub(super) fn split_streaming_text_blocks(text: &str) -> Vec<&str> {
    if text.len() <= STREAM_BLOCK_MIN_BYTES {
        return vec![text];
    }
    let bytes = text.as_bytes();
    let mut blocks = Vec::new();
    let mut block_start = 0usize;
    let mut search_from = STREAM_BLOCK_MIN_BYTES;
    while search_from < bytes.len() {
        let Some(rel_nl) = bytes[search_from..].iter().position(|&b| b == b'\n') else {
            break;
        };
        let nl = search_from + rel_nl;
        if nl + 1 >= bytes.len() {
            break;
        }
        blocks.push(&text[block_start..nl]);
        block_start = nl + 1;
        search_from = block_start.saturating_add(STREAM_BLOCK_MIN_BYTES);
    }
    blocks.push(&text[block_start..]);
    blocks
}

fn render_streaming_text_blocks(ui: &mut egui::Ui, text: &str, size: f32, color: Color32) {
    let blocks = split_streaming_text_blocks(text);
    if blocks.len() == 1 {
        ui.add(
            egui::Label::new(egui::RichText::new(blocks[0]).size(size).color(color)).wrap(),
        );
    } else {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            for block in blocks {
                ui.add(
                    egui::Label::new(egui::RichText::new(block).size(size).color(color)).wrap(),
                );
            }
        });
    }
}

const AI_VALIDATION_SYNC_REFUSAL: &str =
    "此协作会话尚不支持同步数据验证，不能清除全部。请升级客户端，或改用清空内容、清除格式";

impl SheetApp {
    fn resolve_sheet_index(&self, name: Option<&str>) -> Option<usize> {
        WorkbookToolView { wb: &self.wb, sheet_idx: self.sheet_idx }.resolve_sheet_index(name)
    }

    pub(crate) fn execute_ai_tool(&mut self, tc: &ToolCallSpec, ctx: &egui::Context) -> AiToolOutput {
        let checkpoint = self.undo.checkpoint();
        let output = match tc.name.as_str() {
            "inspect_workbook" => {
                // Pinned by the turn; direct calls (tests, older turns) fall back to the live view.
                let sheet = tc.arguments["sheet"]
                    .as_str()
                    .and_then(|name| self.resolve_sheet_index(Some(name)))
                    .unwrap_or(self.sheet_idx);
                let selection = tc.arguments["selection"]
                    .as_str()
                    .and_then(checked_ai_range)
                    .or_else(|| (sheet == self.sheet_idx).then(|| self.sel_rect()))
                    .unwrap_or((0, 0, 0, 0));
                AiToolOutput::Ready(
                    "读取工作簿概览".into(),
                    json!({"ok": true, "overview": build_workbook_context(self, sheet, selection)}),
                )
            }
            "inspect_sheet_objects" => self.tool_inspect_sheet_objects(&tc.arguments).into(),
            "inspect_sheet" | "search_cells" | "eval_preview" => {
                let tc = tc.clone();
                self.with_calculated_ai_view(ctx, Box::new(move |view| match tc.name.as_str() {
                    "inspect_sheet" => view.tool_inspect_sheet(&tc.arguments),
                    "search_cells" => view.tool_search_cells(&tc.arguments),
                    _ => view.tool_eval_preview(&tc.arguments),
                }))
            }
            "set_cells" | "fill_formula_range" => {
                let before = self.ai_calc_revision();
                let write = if tc.name == "set_cells" {
                    self.tool_set_cells(&tc.arguments, false)
                } else {
                    self.tool_fill_formula_range(&tc.arguments, false)
                };
                match write {
                    Ok((written, _)) => {
                        self.note_ai_written_cells(before, written.sheet_id, &written.keys);
                        self.with_calculated_ai_view(ctx, Box::new(move |view| written.result(view.wb)))
                    }
                    Err(result) => result.into(),
                }
            }
            "style_range" => self.tool_style_range(&tc.arguments).into(),
            "verify_workbook_result" => self.start_ai_verification(ctx, tc.arguments.clone()),
            "profile_columns" => self.start_ai_profile(ctx, tc.arguments.clone()),
            name if workbook_commands::TOOLS.contains(&name) =>
                self.ai_workbook_command(name, &tc.arguments).into(),
            "manage_sheet" => self.tool_manage_sheet(&tc.arguments).into(),
            "data_operation" => self.tool_data_operation(&tc.arguments),
            "inspect_comments" => self.tool_inspect_comments(&tc.arguments).into(),
            "manage_comments" => self.tool_manage_comments(&tc.arguments).into(),
            "run_python" => self.tool_run_python_sync(&tc.arguments).into(),
            other => AiToolOutput::Ready(format!("未知工具：{other}"),
                json!({"ok": false, "error": format!("不支持的工具名称: {other}")})),
        };
        if !matches!(output, AiToolOutput::Reordering { .. })
            && let Some(last) = self.ai.messages.last_mut()
        {
            last.undo_ids.extend(self.undo.ids_since(checkpoint));
        }
        output
    }

    fn tool_run_python_sync(&mut self, args: &JsonValue) -> (String, JsonValue) {
        self.ai.sync_sandbox_mounts_for_doc(self.doc_uid);
        let code = args
            .get("code")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_owned();
        let summary = args
            .get("summary")
            .and_then(JsonValue::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("执行 Python 沙箱脚本")
            .to_owned();
        if code.trim().is_empty() {
            return (
                format!("Python 沙箱失败：{summary}"),
                json!({"ok": false, "summary": summary, "error": "run_python 缺少非空 code 参数"}),
            );
        }
        let sheets: Vec<_> = self.wb.sheets.iter().map(|s| s.name.clone()).collect();
        if let Err(error) = crate::ai_sandbox::preflight::check(
            &code, &sheets, &self.ai.sandbox_mounts, None, &Default::default(),
        ) {
            let hint = turn::sandbox_error_steering_hint(&error)
                .unwrap_or("脚本预检未通过（尚未执行任何写入），请先修正语法、参数或工作表/文件路径。");
            return (
                format!("Python 预检拒绝：{error}"),
                json!({
                    "ok": false,
                    "executed": false,
                    "error_code": "python_preflight",
                    "error": error,
                    "hint": hint,
                }),
            );
        }
        let input_mounts = crate::ai_sandbox::mount_specs_from_paths(&self.ai.sandbox_mounts);
        let output_dir = self
            .effective_ai_output_dir()
            .map(|(dir, _)| crate::ai_sandbox::OutputDirSpec::new_lazy(dir));
        let Some(target) = self.python_target_sheet() else {
            let err = "提问时的工作表已不存在，已停止 Python 操作。";
            return (err.into(), json!({"ok": false, "error": err}));
        };
        let wb_ref = self.ai_calculated_workbook().unwrap_or(&self.wb);
        let bridge = match crate::ai_sandbox::host_ops::WorkbookBridge::from_calculated_workbook(
            wb_ref,
            &self.wb,
            target,
            &input_mounts,
            output_dir.clone(),
        ) {
            Ok(b) => b,
            Err(err) => {
                return (
                    format!("Python 沙箱挂载初始化失败：{summary}"),
                    json!({"ok": false, "summary": summary, "error": err.to_string()}),
                );
            }
        };
        let progress = Arc::new(crate::ai_sandbox::SandboxProgress::new());
        let cancel = crate::ai_sandbox::SandboxCancel::new();
        let mut bridge = bridge
            .with_progress(progress.clone())
            .with_cancel(cancel.clone());
        let mut config = crate::ai_sandbox::SandboxConfig::new(code);
        config.input_mounts = input_mounts;
        config.output_dir = output_dir;
        config.progress = Some(progress);
        let outcome = crate::ai_sandbox::run_sandbox_subprocess(&config, &mut bridge, &cancel);
        let output_root = bridge.output_root().map(std::path::Path::to_path_buf);
        let created_exports = bridge.exported_files().to_vec();
        let business_check = bridge.business_receipt();
        let [ledger_check, combine_check] = bridge.job_receipts();
        let file_check = bridge.file_verification();
        let (label, mut result) = match outcome {
            Ok(sbx_res) => {
                let patch = bridge.into_patch();
                if (self.net.is_some() || self.doc.collab.room_lost) && patch.requires_room_receipt() {
                    let err = "协作图片和工作表操作需要等待主持人确认，请在 AI 对话中执行。";
                    (err.into(), json!({"ok": false, "error": err}))
                } else {
                    let summary_lines = patch.summary_lines();
                    let switched = patch.requested_sheet_switch();
                    match patch.commit_to_app(self) {
                        Ok(receipt) => {
                            self.ai.record_python_exports(
                                receipt.output_root.as_deref(),
                                &receipt.exported_files,
                            );
                            if receipt.mutated_workbook || switched {
                                self.ai.calc_base = None;
                                self.ai.runtime_python_snapshot = None;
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
                            (
                                format!("Python 沙箱：{summary}{detail}"),
                                json!({
                                    "ok": true,
                                    "summary": summary,
                                    "value": sbx_res.value,
                                    "stdout": sbx_res.stdout,
                                    "elapsed_ms": sbx_res.stats.elapsed_ms,
                                    "mutated_workbook": receipt.mutated_workbook,
                                    "active_sheet": receipt.active_sheet,
                                    "created_sheets": receipt.created_sheets,
                                    "renamed_sheets": receipt.renamed_sheets,
                                    "exported_files": exported,
                                }),
                            )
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
            }
            Err(err) => {
                let msg = err.user_message();
                let mut payload = json!({
                    "ok": false,
                    "summary": summary,
                    "error": msg,
                    "stdout": err.stdout(),
                });
                if let Some(hint) = turn::sandbox_error_steering_hint(&msg) {
                    payload["hint"] = json!(hint);
                }
                (format!("Python 沙箱执行失败：{summary}"), payload)
            }
        };
        if !created_exports.is_empty() {
            self.ai.record_python_exports(output_root.as_deref(), &created_exports);
        }
        if let Some(obj) = result.as_object_mut() {
            if let Some(v) = business_check {
                obj.insert("business_check".into(), v);
            }
            if let Some(v) = ledger_check {
                obj.insert("ledger_check".into(), v);
            }
            if let Some(v) = combine_check {
                obj.insert("combine_check".into(), v);
            }
            if let Some(v) = file_check {
                obj.insert("file_check".into(), v);
            }
        }
        (label, result)
    }

    #[cfg(test)]
    pub(crate) fn undo_last_ai_change(&mut self) {
        let Some(msg_idx) = self.ai.messages.iter().rposition(|m| !m.undo_ids.is_empty()) else {
            return;
        };
        self.undo_ai_message(msg_idx);
    }

    // Until Loaded installs the new workbook, the old UID and revision still match.
    // While a collab guest is still joining or downloading a snapshot (`in_snapshot` or
    // `!joined_doc`), sheets may be cleared or partially populated.
    fn check_ai_workbook_ready(&self) -> Result<(), &'static str> {
        if self.tasks.awaiting_open_workbook() {
            return Err("正在打开工作簿，请在加载完成后重试。");
        }
        if self.doc.collab.in_snapshot || (self.is_collab_guest() && !self.doc.collab.joined_doc) {
            return Err("正在同步协作工作簿快照，请在同步完成后重试。");
        }
        Ok(())
    }

    fn finish_edit_for_ai(&mut self) -> bool {
        if let Err(reason) = self.check_ai_workbook_ready() {
            self.ai.status_hint = reason.into();
            return false;
        }
        if !self.finish_pending_edit() {
            self.ai.status_hint = self.status.clone();
            return false;
        }
        true
    }

    pub(crate) fn undo_ai_message(&mut self, msg_idx: usize) {
        if self.ai.busy || !self.ai_session_matches_active_doc() {
            self.ai.status_hint = "请回到原工作簿并等待 AI 操作完成".into();
            return;
        }
        if !self.finish_edit_for_ai() {
            return;
        }
        let Some(ids) = self.ai.messages.get(msg_idx).map(|m| m.undo_ids.clone()) else {
            return;
        };
        if ids.is_empty() {
            return;
        }
        if let Err(msg) = crate::structural_ops::preview_ai_undo(self, &ids) {
            self.ai.status_hint = msg;
            return;
        }
        if !self.undo.prepare_group_undo(&ids) {
            self.ai.status_hint = "无法单独撤销本轮修改：历史已变更，或后续编辑与其重叠".into();
            return;
        }
        while let Some(id) = self
            .ai
            .messages
            .get(msg_idx)
            .and_then(|m| m.undo_ids.last().copied())
        {
            if self.undo.next_undo_id() != Some(id) {
                self.ai.status_hint = "撤销历史已变更".into();
                return;
            }
            let complete = self.apply_undo_single(false);
            if self.undo.next_undo_id() == Some(id) {
                if complete {
                    self.bind_queued_ai_undo(msg_idx, id);
                }
                self.ai.status_hint = self.status.clone();
                return;
            }
            self.ai.messages[msg_idx].undo_ids.pop();
            if !complete {
                self.ai.status_hint = self.status.clone();
                return;
            }
        }
        self.ai.status_hint = "已撤销本轮记录的表格编辑".into();
    }

    #[cfg(test)]
    fn apply_ai_write_tool(
        &mut self,
        tc: &ToolCallSpec,
        defer_recalc: bool,
    ) -> Result<(WrittenCells, Vec<(usize, u32, u32)>), (String, JsonValue)> {
        let checkpoint = self.undo.checkpoint();
        let res = if tc.name == "set_cells" {
            self.tool_set_cells(&tc.arguments, defer_recalc)
        } else {
            self.tool_fill_formula_range(&tc.arguments, defer_recalc)
        };
        if res.is_ok()
            && let Some(last) = self.ai.messages.last_mut()
        {
            last.undo_ids.extend(self.undo.ids_since(checkpoint));
        }
        res
    }

    #[cfg(test)]
    pub(crate) fn apply_ai_write_tool_for_test(
        &mut self,
        tc: &ToolCallSpec,
        defer_recalc: bool,
    ) -> Result<Vec<(usize, u32, u32)>, (String, JsonValue)> {
        self.apply_ai_write_tool(tc, defer_recalc)
            .map(|(_, touched)| touched)
    }

    fn tool_set_cells(
        &mut self,
        args: &JsonValue,
        defer_recalc: bool,
    ) -> Result<(WrittenCells, Vec<(usize, u32, u32)>), (String, JsonValue)> {
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return Err(("写入失败".into(), json!({"ok": false, "error": "未找到指定工作表"})));
        };
        let Some(edits) = args.get("edits").and_then(|v| v.as_array()) else {
            return Err(("写入失败".into(), json!({"ok": false, "error": "缺少 edits 数组"})));
        };
        if edits.is_empty() || edits.len() > 2000 {
            return Err((
                "写入失败".into(),
                json!({"ok": false, "error": "单次 edits 数量需在 1..=2000 之间"}),
            ));
        }
        let mut parsed = Vec::with_capacity(edits.len());
        let mut keys = Vec::with_capacity(edits.len());
        let mut seen_keys = BTreeSet::new();
        for item in edits {
            let edit = ParsedEdit::parse(item)
                .map_err(|error| ("写入失败".into(), json!({"ok": false, "error": error})))?;
            if seen_keys.insert((edit.row, edit.col)) {
                keys.push((edit.row, edit.col));
            }
            parsed.push(edit);
        }
        if keys.is_empty() {
            return Err(("写入失败".into(), json!({"ok": false, "error": "没有有效的单元格坐标"})));
        }
        if self.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet)
            && parsed
                .iter()
                .any(|e| e.style.locked.is_some() || e.style.hidden.is_some())
        {
            return Err((
                "写入被保护拒绝".into(),
                json!({"ok": false, "error": "工作表已受保护，不能更改单元格锁定或隐藏公式属性"}),
            ));
        }
        if self.preflight_cell_write_access(
            si,
            "AI 写入单元格",
            parsed.iter().map(|e| ((e.row, e.col), e.cell.is_some(), e.has_style())),
        ).is_err() {
            return Err(("写入被保护/锁定拒绝".into(), json!({"ok": false, "error": self.status})));
        }

        if let Err(error) = ai_objects_ops::ensure_table_headers_kept(
            self.wb.sheet(si),
            parsed.iter().filter_map(|e| Some((e.row, e.col, e.cell.as_ref()?))),
        ) {
            return Err(("写入失败".into(), json!({"ok": false, "error": error})));
        }

        let has_rich = parsed.iter().any(|e| e.rich_runs.is_some());
        if has_rich {
            if self.doc.collab.room_lost {
                return Err((
                    "写入失败".into(),
                    json!({"ok": false, "error": "协作连接中断，重连后再写入富文本单元格"}),
                ));
            }
            let base_style_count = self.wb.styles.len();
            let defer_style_intern = self.net.is_some();
            let mut staged_styles = self.wb.styles.clone();
            let mut room_sim_styles = defer_style_intern.then(|| self.wb.styles.clone());
            let mut intent = sheetcore::tx::SheetPasteIntent::new(si);
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            let mut cell_map: std::collections::BTreeMap<
                (u32, u32),
                (
                    Option<Cell>,
                    Option<sheetcore::style::CellStyle>,
                    sheetcore::tx::PasteRichWrite,
                ),
            > = std::collections::BTreeMap::new();
            for edit in &parsed {
                let (r, c) = (edit.row, edit.col);
                let entry = cell_map.entry((r, c)).or_insert_with(|| {
                    (None, None, sheetcore::tx::PasteRichWrite::Preserve)
                });
                if let Some(ref cell) = edit.cell {
                    entry.0 = Some(cell.clone());
                    req.content_cells.push((r, c));
                    entry.2 = match &edit.rich_runs {
                        Some(runs) => sheetcore::tx::PasteRichWrite::Set(runs.clone()),
                        None => sheetcore::tx::PasteRichWrite::Clear,
                    };
                }
                if edit.has_style() {
                    let st = entry.1.get_or_insert_with(|| {
                        let sid = self.wb.sheet(si).style_of(r, c);
                        self.wb.styles.get(sid).clone()
                    });
                    edit.apply_style(st);
                    req.format_cell_coords.push((r, c));
                }
                if edit.rich_runs.is_some() {
                    req.format_cell_coords.push((r, c));
                }
            }
            for ((r, c), (cell, style_opt, rich)) in cell_map {
                let style = if let Some(st) = style_opt {
                    let orig_sid = self.wb.sheet(si).style_of(r, c);
                    let Some(nsid) = staged_styles.try_intern_derived(orig_sid, st) else {
                        let reason = "工作簿格式数量已达上限，未写入本次修改";
                        return Err((reason.into(), json!({"ok": false, "error": reason})));
                    };
                    if nsid == orig_sid {
                        None
                    } else if !defer_style_intern || usize::from(nsid) < base_style_count {
                        Some(sheetcore::tx::PasteStyleWrite::Id(nsid))
                    } else {
                        let resolved_st = staged_styles.get(nsid).clone();
                        let quote_prefix = staged_styles.quote_of(nsid);
                        if let Some(sim) = room_sim_styles.as_mut()
                            && sim
                                .try_intern_with_ext(
                                    resolved_st.clone(),
                                    sheetcore::style_theme::XfTheme::default(),
                                    None,
                                    quote_prefix,
                                )
                                .is_none()
                        {
                            let reason = "工作簿格式数量已达上限，未写入本次修改";
                            return Err((reason.into(), json!({"ok": false, "error": reason})));
                        }
                        Some(sheetcore::tx::PasteStyleWrite::Style {
                            style: resolved_st,
                            quote_prefix,
                        })
                    }
                } else {
                    None
                };
                if cell.is_none()
                    && style.is_none()
                    && !matches!(rich, sheetcore::tx::PasteRichWrite::Set(_))
                {
                    continue;
                }
                intent.writes.push(sheetcore::tx::PasteCellWrite {
                    row: r,
                    col: c,
                    cell,
                    dynamic: None,
                    style,
                    rich,
                });
            }
            if intent.writes.is_empty() {
                return Ok((
                    WrittenCells {
                        sheet_id: self.wb.sheet(si).identity,
                        label: "写入 0 个单元格".into(),
                        metadata: json!({"ok": true, "written": 0}),
                        sample_limit: 12,
                        keys: Vec::new(),
                    },
                    Vec::new(),
                ));
            }
            let queued_before = self.last_forward_paste_tx();
            let prev_styles = (!defer_style_intern)
                .then(|| std::mem::replace(&mut self.wb.styles, staged_styles));
            let paste_res =
                self.execute_ai_sheet_paste(intent, &req, "AI 写入", (si, keys[0].0, keys[0].1));
            match paste_res {
                Ok(crate::tx_exec::ValuesBatchOutcome::Committed(_)) => {
                    return Ok((
                        WrittenCells {
                            sheet_id: self.wb.sheet(si).identity,
                            label: format!("写入 {} 个单元格", parsed.len()),
                            metadata: json!({"ok": true, "written": parsed.len()}),
                            sample_limit: 12,
                            keys,
                        },
                        Vec::new(),
                    ));
                }
                Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => {
                    if let Some(ps) = prev_styles {
                        self.wb.styles = ps;
                    }
                    return Ok((
                        WrittenCells {
                            sheet_id: self.wb.sheet(si).identity,
                            label: "写入 0 个单元格".into(),
                            metadata: json!({"ok": true, "written": 0}),
                            sample_limit: 12,
                            keys: Vec::new(),
                        },
                        Vec::new(),
                    ));
                }
                Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => {
                    if let Some(ps) = prev_styles {
                        self.wb.styles = ps;
                    }
                    let tx_id = self
                        .last_forward_paste_tx()
                        .filter(|&x| Some(x) != queued_before);
                    return Ok((
                        WrittenCells {
                            sheet_id: self.wb.sheet(si).identity,
                            label: format!("写入 {} 个单元格（等待协作确认）", parsed.len()),
                            metadata: json!({
                                "ok": true,
                                "written": parsed.len(),
                                "pending_room_tx": tx_id,
                                "pending_conditional_paste": true,
                            }),
                            sample_limit: 12,
                            keys,
                        },
                        Vec::new(),
                    ));
                }
                Err(
                    sheetcore::tx::TxError::CollabRejected | sheetcore::tx::TxError::WriteBlocked,
                ) => {
                    if let Some(ps) = prev_styles {
                        self.wb.styles = ps;
                    }
                    return Err((
                        "写入被保护/锁定拒绝".into(),
                        json!({"ok": false, "error": self.status}),
                    ));
                }
                Err(err) => {
                    if let Some(ps) = prev_styles {
                        self.wb.styles = ps;
                    }
                    return Err((
                        "写入失败".into(),
                        json!({"ok": false, "error": err.message()}),
                    ));
                }
            }
        }

        let original_styles = self.wb.styles.clone();
        let mut writes = Vec::with_capacity(parsed.len());
        let mut pending_styles: std::collections::HashMap<(u32, u32), u16> =
            std::collections::HashMap::new();
        for edit in &parsed {
            let style = if edit.has_style() {
                let sid = *pending_styles
                    .entry((edit.row, edit.col))
                    .or_insert_with(|| self.wb.sheet(si).style_of(edit.row, edit.col));
                let mut st = self.wb.styles.get(sid).clone();
                edit.apply_style(&mut st);
                let nsid = self.wb.styles.intern_derived(sid, st);
                pending_styles.insert((edit.row, edit.col), nsid);
                Some(nsid)
            } else {
                None
            };
            if edit.cell.is_some() || style.is_some() {
                writes.push(sheetcore::tx::CellWrite {
                    row: edit.row,
                    col: edit.col,
                    cell: edit.cell.clone(),
                    style,
                });
            }
        }
        if self.wb.styles.allocation_failures() != original_styles.allocation_failures() {
            self.wb.styles = original_styles;
            let reason = "工作簿格式数量已达上限，未写入本次修改";
            return Err((reason.into(), json!({"ok": false, "error": reason})));
        }
        let intent = sheetcore::tx::CellBatchIntent { sheet: si, writes };
        let outcome = match self.execute_ai_formula_batch(
            intent,
            "AI 写入",
            (si, keys[0].0, keys[0].1),
            defer_recalc,
        ) {
            Ok(outcome) => {
                if outcome.entry_id == 0 {
                    self.wb.styles = original_styles;
                }
                outcome
            }
            Err(sheetcore::tx::TxError::CollabRejected | sheetcore::tx::TxError::WriteBlocked) => {
                self.wb.styles = original_styles;
                return Err(("写入被保护/锁定拒绝".into(), json!({"ok": false, "error": self.status})));
            }
            Err(err) => {
                self.wb.styles = original_styles;
                return Err(("写入失败".into(), json!({"ok": false, "error": err.message()})));
            }
        };
        let touched = outcome.deferred_recalc_cells;

        Ok((
            WrittenCells {
                sheet_id: self.wb.sheet(si).identity,
                label: format!("写入 {} 个单元格", parsed.len()),
                metadata: json!({"ok": true, "written": parsed.len()}),
                sample_limit: 12,
                keys,
            },
            touched,
        ))
    }

    fn parse_and_preflight_fill_formula_range(
        &mut self,
        args: &JsonValue,
    ) -> Result<sheet_results::FillFormulaSpec, (String, JsonValue)> {
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return Err(("填充公式失败".into(), json!({"ok": false, "error": "未找到工作表"})));
        };
        let Some(range_str) = args.get("range").and_then(|v| v.as_str()) else {
            return Err(("填充公式失败".into(), json!({"ok": false, "error": "缺少 range"})));
        };
        let Some((r1, c1, r2, c2)) = checked_ai_range(range_str) else {
            return Err(("填充公式失败".into(), json!({"ok": false, "error": "range 格式无效"})));
        };
        let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
        if area == 0 || area > 50_000 {
            return Err(("填充公式失败".into(), json!({"ok": false, "error": "区域大小超出范围 (1..=50000)"})));
        }
        let raw_f = args
            .get("top_left_formula")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let body = raw_f.strip_prefix('=').unwrap_or(raw_f);
        if body.is_empty() {
            return Err(("填充公式失败".into(), json!({"ok": false, "error": "缺少 top_left_formula"})));
        }
        let fmt = args.get("format").and_then(|v| v.as_str()).map(str::to_string);
        // O(1) rectangle preflight via sparse protection & lock indexes before translating
        // formulas or interning styles, avoiding a duplicate 50k-cell coordinate expansion.
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
        req.content_rects.push((r1, c1, r2, c2));
        if fmt.is_some() {
            req.format_cell_rects.push((r1, c1, r2, c2));
        }
        if self.preflight_access(&req, "AI 填充公式").is_err() {
            return Err(("填充被保护/锁定拒绝".into(), json!({"ok": false, "error": self.status})));
        }
        let sh = self.wb.sheet(si);
        ai_objects_ops::ensure_range_avoids_table_headers(sh, (r1, c1, r2, c2))
            .map_err(|error| ("填充公式失败".into(), json!({"ok": false, "error": error})))?;
        Ok(sheet_results::FillFormulaSpec {
            si,
            sheet_id: sh.identity,
            sh_name: sh.name.clone(),
            rect: (r1, c1, r2, c2),
            body: body.to_owned(),
            fmt,
        })
    }

    fn fill_formula_range_needs_async(args: &JsonValue) -> bool {
        args.get("range")
            .and_then(|v| v.as_str())
            .and_then(checked_ai_range)
            .is_some_and(|(r1, c1, r2, c2)| {
                let area = (r2 - r1 + 1) as u64 * (c2 - c1 + 1) as u64;
                area > sheet_results::FILL_FORMULA_ASYNC_THRESHOLD && area <= 50_000
            })
    }

    fn start_ai_fill_formula_prep(
        &mut self,
        args: &JsonValue,
        ctx: &egui::Context,
    ) -> Result<
        (
            mpsc::Receiver<Option<sheet_results::PreparedFillFormulaRange>>,
            Arc<std::sync::atomic::AtomicBool>,
            u64,
        ),
        (String, JsonValue),
    > {
        let spec = self.parse_and_preflight_fill_formula_range(args)?;
        let sheet_id = spec.sheet_id;
        let sheet_snap = spec
            .fmt
            .as_ref()
            .map(|_| self.wb.sheet(spec.si).search_snapshot());
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let wake = ctx.clone();
        if let Err(error) = std::thread::Builder::new()
            .name("ai-fill-formula-prep".into())
            .spawn(move || {
                let prepared = sheet_results::build_fill_formula_writes(
                    &spec,
                    sheet_snap.as_ref(),
                    Some(&worker_cancel),
                );
                let _ = tx.send(prepared);
                wake.request_repaint();
            })
        {
            return Err((
                "填充公式失败".into(),
                json!({"ok": false, "error": format!("无法启动后台公式准备：{error}")}),
            ));
        }
        Ok((rx, cancel, sheet_id))
    }

    fn commit_prepared_fill_formula_range(
        &mut self,
        mut prepared: sheet_results::PreparedFillFormulaRange,
        defer_recalc: bool,
        recheck_rect_preflight: bool,
    ) -> Result<(WrittenCells, Vec<(usize, u32, u32)>), (String, JsonValue)> {
        let si = prepared.si;
        if self.wb.sheets.get(si).map(|s| s.identity) != Some(prepared.sheet_id) {
            return Err(("填充公式失败".into(), json!({"ok": false, "error": "目标工作表已变更"})));
        }
        let (r1, c1, r2, c2) = prepared.rect;
        if recheck_rect_preflight && prepared.fmt.is_some() {
            let mut req = crate::tx_exec::AccessRequirements::for_sheet(si);
            req.content_rects.push((r1, c1, r2, c2));
            req.format_cell_rects.push((r1, c1, r2, c2));
            if self.preflight_access(&req, "AI 填充公式").is_err() {
                return Err(("填充被保护/锁定拒绝".into(), json!({"ok": false, "error": self.status})));
            }
        }
        let original_styles = self.wb.styles.clone();
        if let (Some(fstr), Some((cell_sids, unique_sids))) =
            (prepared.fmt.as_ref(), prepared.style_sids.take())
        {
            if unique_sids.len() == 1 {
                let sid = unique_sids[0];
                let mut st = self.wb.styles.get(sid).clone();
                st.format = fstr.clone();
                let nsid = self.wb.styles.intern_derived(sid, st);
                for w in &mut prepared.writes {
                    w.style = Some(nsid);
                }
            } else {
                let mut style_map: std::collections::HashMap<u16, u16> =
                    std::collections::HashMap::with_capacity(unique_sids.len());
                for sid in unique_sids {
                    let mut st = self.wb.styles.get(sid).clone();
                    st.format = fstr.clone();
                    let nsid = self.wb.styles.intern_derived(sid, st);
                    style_map.insert(sid, nsid);
                }
                for (w, sid) in prepared.writes.iter_mut().zip(cell_sids) {
                    w.style = style_map.get(&sid).copied();
                }
            }
        }
        if self.wb.styles.allocation_failures() != original_styles.allocation_failures() {
            self.wb.styles = original_styles;
            let reason = "工作簿格式数量已达上限，未写入本次修改";
            return Err((reason.into(), json!({"ok": false, "error": reason})));
        }
        let intent = sheetcore::tx::CellBatchIntent {
            sheet: si,
            writes: prepared.writes,
        };
        let outcome = match self.execute_ai_formula_batch(
            intent,
            "AI 填充公式",
            (si, r1, c1),
            defer_recalc,
        ) {
            Ok(outcome) => {
                if outcome.entry_id == 0 {
                    self.wb.styles = original_styles;
                }
                outcome
            }
            Err(sheetcore::tx::TxError::CollabRejected | sheetcore::tx::TxError::WriteBlocked) => {
                self.wb.styles = original_styles;
                return Err(("填充被保护/锁定拒绝".into(), json!({"ok": false, "error": self.status})));
            }
            Err(err) => {
                self.wb.styles = original_styles;
                return Err(("填充公式失败".into(), json!({"ok": false, "error": err.message()})));
            }
        };
        let touched = outcome.deferred_recalc_cells;

        let span = range_label((r1, c1), (r2, c2));
        Ok((
            WrittenCells {
                sheet_id: prepared.sheet_id,
                label: format!("填充公式 {}!{span}", prepared.sh_name),
                metadata: json!({"ok": true, "range": span, "count": prepared.keys.len()}),
                sample_limit: 8,
                keys: prepared.keys,
            },
            touched,
        ))
    }

    fn tool_fill_formula_range(
        &mut self,
        args: &JsonValue,
        defer_recalc: bool,
    ) -> Result<(WrittenCells, Vec<(usize, u32, u32)>), (String, JsonValue)> {
        let spec = self.parse_and_preflight_fill_formula_range(args)?;
        let sheet_snap = spec
            .fmt
            .as_ref()
            .map(|_| self.wb.sheet(spec.si).search_snapshot());
        let prepared = sheet_results::build_fill_formula_writes(&spec, sheet_snap.as_ref(), None)
            .expect("sync fill formula prep cannot cancel");
        self.commit_prepared_fill_formula_range(prepared, defer_recalc, false)
    }

    fn parse_and_preflight_style_range(
        &mut self,
        args: &JsonValue,
    ) -> Result<sheet_results::StyleRangeSpec, (String, JsonValue)> {
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return Err(("设置样式失败".into(), json!({"ok": false, "error": "未找到工作表"})));
        };
        let Some(range_str) = args.get("range").and_then(|v| v.as_str()) else {
            return Err(("设置样式失败".into(), json!({"ok": false, "error": "缺少 range"})));
        };
        let Some(rect) = checked_ai_style_range(range_str) else {
            return Err(("设置样式失败".into(), json!({"ok": false, "error": "range 格式无效"})));
        };
        let style = AiStyleSpec::parse(args, rect)?;
        if self.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet)
            && (style.locked.is_some() || style.hidden.is_some())
        {
            return Err((
                "设置样式被保护拒绝".into(),
                json!({"ok": false, "error": "工作表已受保护，不能更改单元格锁定或隐藏公式属性"}),
            ));
        }
        let (r1, c1, r2, c2) = rect;
        let visible_rects = {
            let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
            let vis = scoped.app.visible_rects_for_filter(&[rect]);
            if !crate::cell_edit_ops::preflight_style_non_axis_rects(scoped.app, &vis) {
                return Err((
                    "设置样式被保护/锁定拒绝".into(),
                    json!({"ok": false, "error": scoped.app.status}),
                ));
            }
            vis
        };
        let sheet_id = self.wb.sheet(si).identity;
        Ok(sheet_results::StyleRangeSpec {
            si,
            sheet_id,
            rect,
            visible_rects,
            style,
        })
    }

    fn style_range_needs_async(args: &JsonValue) -> bool {
        args.get("range")
            .and_then(|v| v.as_str())
            .and_then(checked_ai_style_range)
            .is_some_and(|rect @ (r1, c1, r2, c2)| {
                if crate::cell_edit_ops::is_axis_rect(rect) {
                    return false;
                }
                let area = u64::from(r2 - r1 + 1).saturating_mul(u64::from(c2 - c1 + 1));
                area > sheet_results::STYLE_RANGE_ASYNC_THRESHOLD && area <= AI_STYLE_RANGE_MAX_CELLS
            })
    }

    fn start_ai_style_range_prep(
        &mut self,
        args: &JsonValue,
        ctx: &egui::Context,
    ) -> Result<
        (
            mpsc::Receiver<Option<sheet_results::PreparedStyleRange>>,
            Arc<std::sync::atomic::AtomicBool>,
            u64,
            bool,
        ),
        (String, JsonValue),
    > {
        let spec = self.parse_and_preflight_style_range(args)?;
        let sheet_id = spec.sheet_id;
        let has_net = self.net.is_some();
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let wake = ctx.clone();
        let spawned = if !has_net {
            let sheet_clone = self.wb.sheet(spec.si).clone();
            let styles_clone = self.wb.styles.clone();
            std::thread::Builder::new()
                .name("ai-style-range-prep".into())
                .spawn(move || {
                    let prepared = sheet_results::build_style_range_prep_offline(
                        spec,
                        sheet_clone,
                        styles_clone,
                        Some(&worker_cancel),
                    );
                    let _ = tx.send(prepared);
                    wake.request_repaint();
                })
        } else {
            let sheet_snap = self.wb.sheet(spec.si).search_snapshot();
            std::thread::Builder::new()
                .name("ai-style-range-prep".into())
                .spawn(move || {
                    let prepared = sheet_results::build_style_range_prep_lan(
                        spec,
                        sheet_snap,
                        Some(&worker_cancel),
                    );
                    let _ = tx.send(prepared);
                    wake.request_repaint();
                })
        };
        if let Err(error) = spawned {
            return Err((
                "设置样式失败".into(),
                json!({"ok": false, "error": format!("无法启动后台样式准备：{error}")}),
            ));
        }
        Ok((rx, cancel, sheet_id, has_net))
    }

    fn commit_prepared_style_range(
        &mut self,
        prepared: sheet_results::PreparedStyleRange,
    ) -> (String, JsonValue) {
        let Some(si) = self.wb.sheets.iter().position(|s| s.identity == prepared.sheet_id) else {
            return ("设置样式失败".into(), json!({"ok": false, "error": "目标工作表已变更"}));
        };
        if self.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet)
            && (prepared.style.locked.is_some() || prepared.style.hidden.is_some())
        {
            return (
                "设置样式被保护拒绝".into(),
                json!({"ok": false, "error": "工作表已受保护，不能更改单元格锁定或隐藏公式属性"}),
            );
        }
        let (r1, c1, r2, c2) = prepared.rect;
        let span = range_label((r1, c1), (r2, c2));
        match prepared.payload {
            sheet_results::PreparedStylePayload::OfflineSheet {
                sheet,
                styles,
                changed,
            } => {
                if styles.allocation_failures() != self.wb.styles.allocation_failures() {
                    crate::recalc_sched::dispose_large_value((sheet, styles));
                    return (
                        format!("设置样式 {span} 未执行"),
                        json!({"ok": false, "error": "样式数量已达上限，区域未更改"}),
                    );
                }
                if !changed {
                    let ok = {
                        let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
                        crate::cell_edit_ops::preflight_style_non_axis_rects(
                            scoped.app,
                            &prepared.visible_rects,
                        )
                    };
                    crate::recalc_sched::dispose_large_value((sheet, styles));
                    if !ok {
                        return (
                            format!("设置样式 {span} 未执行"),
                            json!({"ok": false, "error": self.status}),
                        );
                    }
                    return (
                        format!("设置样式 {span}"),
                        json!({"ok": true, "range": span, "changed": false}),
                    );
                }
                let applied = {
                    let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
                    crate::cell_edit_ops::commit_prepared_offline_style_sheet(
                        scoped.app,
                        si,
                        sheet,
                        styles,
                        &prepared.visible_rects,
                        (si, r1, c1),
                        "AI 设置样式",
                    )
                };
                if !applied {
                    return (
                        format!("设置样式 {span} 未执行"),
                        json!({"ok": false, "error": self.status}),
                    );
                }
                (format!("设置样式 {span}"), json!({"ok": true, "range": span}))
            }
            sheet_results::PreparedStylePayload::LanBatch { cells, unique_keys } => {
                let preflight_ok = {
                    let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
                    crate::cell_edit_ops::preflight_style_non_axis_rects(
                        scoped.app,
                        &prepared.visible_rects,
                    )
                };
                if !preflight_ok {
                    return (
                        format!("设置样式 {span} 未执行"),
                        json!({"ok": false, "error": self.status}),
                    );
                }
                let protected_without_fmt_perm = self
                    .wb
                    .sheet(si)
                    .protection
                    .as_ref()
                    .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::FormatCells));
                if protected_without_fmt_perm {
                    let spec = prepared.style;
                    let applied = {
                        let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
                        if !spec.is_edge_dependent() {
                            crate::cell_edit_ops::apply_style_uniform(scoped.app, |st| {
                                spec.apply_uniform(st);
                            })
                        } else {
                            crate::cell_edit_ops::apply_style_rect_edges(scoped.app, |st, edges| {
                                spec.apply_with_edges(st, edges);
                            })
                        }
                    };
                    if !applied {
                        return (
                            format!("设置样式 {span} 未执行"),
                            json!({"ok": false, "error": self.status}),
                        );
                    }
                    return (format!("设置样式 {span}"), json!({"ok": true, "range": span}));
                }
                let mut style_map: std::collections::HashMap<(u16, u8), u16> =
                    std::collections::HashMap::with_capacity(unique_keys.len());
                // Intern all variants privately so an exact hit followed by a
                // failed allocation cannot produce a partial batch.
                let mut candidate = self.wb.styles.clone();
                for (old_sid, mask) in unique_keys {
                    let mut st = candidate.get(old_sid).clone();
                    if prepared.style.is_edge_dependent() {
                        let edges = [
                            (mask & 1) != 0,
                            (mask & 2) != 0,
                            (mask & 4) != 0,
                            (mask & 8) != 0,
                        ];
                        prepared.style.apply_with_edges(&mut st, edges);
                    } else {
                        prepared.style.apply_uniform(&mut st);
                    }
                    let Some(new_sid) = candidate.try_intern_derived(old_sid, st) else {
                        return (
                            format!("设置样式 {span} 未执行"),
                            json!({"ok": false, "error": "样式数量已达上限，区域未更改"}),
                        );
                    };
                    style_map.insert((old_sid, mask), new_sid);
                }
                let mut writes = Vec::new();
                for (r, c, old_sid, mask) in cells {
                    if let Some(&new_sid) = style_map.get(&(old_sid, mask))
                        && new_sid != old_sid
                    {
                        writes.push(sheetcore::tx::CellWrite::style(r, c, new_sid));
                    }
                }
                if writes.is_empty() {
                    return (
                        format!("设置样式 {span}"),
                        json!({"ok": true, "range": span, "changed": false}),
                    );
                }
                let intent = sheetcore::tx::CellBatchIntent { sheet: si, writes };
                let original = std::mem::replace(&mut self.wb.styles, candidate);
                let result = self.execute_cell_batch_tx_detailed(
                    intent,
                    Some("AI 设置样式".into()),
                    (si, r1, c1),
                    false,
                    true,
                );
                if result.is_err() {
                    self.wb.styles = original;
                }
                match result {
                    Ok(_) => (format!("设置样式 {span}"), json!({"ok": true, "range": span})),
                    Err(
                        sheetcore::tx::TxError::CollabRejected
                        | sheetcore::tx::TxError::WriteBlocked,
                    ) => (
                        "设置样式被保护/锁定拒绝".into(),
                        json!({"ok": false, "error": self.status}),
                    ),
                    Err(err) => (
                        "设置样式失败".into(),
                        json!({"ok": false, "error": err.message()}),
                    ),
                }
            }
        }
    }

    fn tool_style_range(&mut self, args: &JsonValue) -> (String, JsonValue) {
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return ("设置样式失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        let Some(range_str) = args.get("range").and_then(|v| v.as_str()) else {
            return ("设置样式失败".into(), json!({"ok": false, "error": "缺少 range"}));
        };
        let Some(rect) = checked_ai_style_range(range_str) else {
            return ("设置样式失败".into(), json!({"ok": false, "error": "range 格式无效"}));
        };
        let (r1, c1, r2, c2) = rect;

        let spec = match AiStyleSpec::parse(args, rect) {
            Ok(spec) => spec,
            Err(error) => return error,
        };
        if self.wb.sheet(si).protection.as_ref().is_some_and(|p| p.sheet)
            && (spec.locked.is_some() || spec.hidden.is_some())
        {
            return (
                "设置样式被保护拒绝".into(),
                json!({"ok": false, "error": "工作表已受保护，不能更改单元格锁定或隐藏公式属性"}),
            );
        }
        let generation = self.doc_gen;
        let applied = {
            let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
            if !spec.is_edge_dependent() {
                crate::cell_edit_ops::apply_style_uniform(scoped.app, |st| {
                    spec.apply_uniform(st);
                })
            } else {
                crate::cell_edit_ops::apply_style_rect_edges(scoped.app, |st, edges| {
                    spec.apply_with_edges(st, edges);
                })
            }
        };

        let span = range_label((r1, c1), (r2, c2));
        if !applied {
            return (format!("设置样式 {span} 未执行"), json!({"ok": false, "error": self.status}));
        }
        if self.doc_gen != generation {
            self.ai.calc_base = None;
            (format!("设置样式 {span}"), json!({"ok": true, "range": span}))
        } else {
            (
                format!("设置样式 {span}"),
                json!({"ok": true, "range": span, "changed": false}),
            )
        }
    }

    pub(super) fn tool_inspect_comments(&self, args: &JsonValue) -> (String, JsonValue) {
        let req_sheet = args
            .get("sheet")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty() && s.trim() != "*");
        let target_sheet = if let Some(name) = req_sheet {
            let Some(si) = self.resolve_sheet_index(Some(name)) else {
                return (
                    format!("读取批注失败：未找到工作表「{name}」"),
                    json!({"ok": false, "error": format!("未找到工作表: {name}")}),
                );
            };
            Some(si)
        } else {
            None
        };
        let status_filter = args
            .get("status")
            .and_then(JsonValue::as_str)
            .unwrap_or("all")
            .trim()
            .to_ascii_lowercase();
        let author_filter = args
            .get("author")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let query_filter = args
            .get("query")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .trim()
            .to_lowercase();
        let limit = args
            .get("limit")
            .and_then(JsonValue::as_u64)
            .map(|n| (n as usize).clamp(1, 500))
            .unwrap_or(100);

        let all = self.collect_comment_items(true);
        let mut matched = Vec::new();
        let mut total_matched = 0usize;
        for item in all {
            if let Some(only) = target_sheet
                && item.sheet_idx != only
            {
                continue;
            }
            match status_filter.as_str() {
                "open" if item.is_thread && item.resolved => continue,
                "resolved" if !item.is_thread || !item.resolved => continue,
                "threaded" if !item.is_thread => continue,
                "legacy" if item.is_thread => continue,
                _ => {}
            }
            if !author_filter.is_empty()
                && !item.author.to_lowercase().contains(&author_filter)
                && !item
                    .entries
                    .iter()
                    .any(|e| e.author.to_lowercase().contains(&author_filter))
            {
                continue;
            }
            if !query_filter.is_empty() {
                let hit = item.cell_addr.to_lowercase().contains(&query_filter)
                    || item.text.to_lowercase().contains(&query_filter)
                    || item.author.to_lowercase().contains(&query_filter)
                    || item
                        .entries
                        .iter()
                        .any(|e| e.text.to_lowercase().contains(&query_filter));
                if !hit {
                    continue;
                }
            }
            total_matched += 1;
            if matched.len() < limit {
                let entries_json: Vec<JsonValue> = item
                    .entries
                    .iter()
                    .map(|e| {
                        json!({
                            "author": e.author,
                            "timestamp": e.timestamp,
                            "text": e.text,
                        })
                    })
                    .collect();
                matched.push(json!({
                    "sheet": item.sheet_name,
                    "cell": item.cell_addr,
                    "cell_value": item.cell_value,
                    "kind": if item.is_thread { "thread" } else { "note" },
                    "resolved": item.resolved,
                    "author": item.author,
                    "text": item.text,
                    "reply_count": item.reply_count,
                    "entries": entries_json,
                }));
            }
        }
        let scope_lbl = target_sheet
            .map(|si| self.wb.sheet(si).name.as_str())
            .unwrap_or("全工作簿");
        (
            format!("读取批注（{scope_lbl}，命中 {total_matched} 条）"),
            json!({
                "ok": true,
                "scope": scope_lbl,
                "total": total_matched,
                "truncated": total_matched > matched.len(),
                "comments": matched,
            }),
        )
    }

    fn tool_manage_comments(&mut self, args: &JsonValue) -> (String, JsonValue) {
        let sheet_name = args.get("sheet").and_then(JsonValue::as_str);
        let Some(si) = self.resolve_sheet_index(sheet_name) else {
            return (
                "管理批注失败：未找到目标工作表".into(),
                json!({"ok": false, "error": "未找到指定工作表"}),
            );
        };
        let Some(ops) = args.get("ops").and_then(JsonValue::as_array) else {
            return (
                "管理批注失败：缺少 ops 数组".into(),
                json!({"ok": false, "error": "缺少 ops 数组"}),
            );
        };
        if ops.is_empty() || ops.len() > 500 {
            return (
                "管理批注失败：单次 ops 数量需在 1..=500 之间".into(),
                json!({"ok": false, "error": "单次 ops 数量需在 1..=500 之间"}),
            );
        }

        // 先校验全部目标坐标并执行写前保护检查
        let parsed_ops = match comment_plan::parse(self.wb.sheet(si), ops) {
            Ok(parsed) => parsed,
            Err(error) => return error,
        };
        let coords = comment_plan::coords(&parsed_ops);
        let touches_threads = comment_plan::touches_threads(self.wb.sheet(si), &parsed_ops);
        if !self.thread_change_allowed(touches_threads)
            || !self.preflight_comment_write_on(si, &coords, "AI 批量管理批注")
        {
            let msg = self.status.clone();
            return (
                format!("管理批注被拒绝：{msg}"),
                json!({"ok": false, "error": msg}),
            );
        }

        // 记录操作前的原始快照，确保整批 AI 批注修改合并为单条原子 MetaEdit 撤销步
        let mut unique_coords = coords.clone();
        unique_coords.sort_unstable();
        unique_coords.dedup();
        let before_notes: std::collections::HashMap<(u32, u32), Option<sheetcore::notes::Note>> =
            unique_coords
                .iter()
                .map(|&(r, c)| {
                    (
                        (r, c),
                        self.wb
                            .sheet(si)
                            .notes
                            .get(&sheetcore::model::CellRef::new(r, c))
                            .cloned(),
                    )
                })
                .collect();
        let before_threads: std::collections::HashMap<
            (u32, u32),
            Option<sheetcore::notes::ThreadedComment>,
        > = unique_coords
            .iter()
            .map(|&(r, c)| {
                (
                    (r, c),
                    self.wb
                        .sheet(si)
                        .threads
                        .get(&sheetcore::model::CellRef::new(r, c))
                        .cloned(),
                )
            })
            .collect();

        let default_author = self.comment_author_default();
        let ts = crate::comments_panel::iso_utc_now();
        let sheet_id = self.wb.sheet(si).identity;
        let mut draft = sheetcore::Sheet::new(&self.wb.sheet(si).name);
        for (&(r, c), note) in &before_notes {
            if let Some(n) = note {
                draft.notes.insert(sheetcore::model::CellRef::new(r, c), n.clone());
            }
        }
        for (&(r, c), thread) in &before_threads {
            if let Some(tc) = thread {
                draft.threads.insert(sheetcore::model::CellRef::new(r, c), tc.clone());
            }
        }
        let (applied, skipped, errors, removed, pin_plan) =
            comment_plan::apply(&mut draft, parsed_ops, &default_author, &ts);

        let mut note_diffs = Vec::new();
        let mut thread_diffs = Vec::new();
        for &(r, c) in &unique_coords {
            let key = sheetcore::model::CellRef::new(r, c);
            let old_n = before_notes.get(&(r, c)).cloned().flatten();
            let new_n = draft.notes.get(&key).cloned();
            if old_n != new_n {
                note_diffs.push(((r, c), old_n, new_n));
            }
            let old_t = before_threads.get(&(r, c)).cloned().flatten();
            let new_t = draft.threads.get(&key).cloned();
            if old_t != new_t {
                thread_diffs.push(((r, c), old_t, new_t));
            }
        }

        let thread_cells: std::collections::HashSet<(u32, u32)> =
            thread_diffs.iter().map(|(pos, _, _)| *pos).collect();
        for &(pos, _, ref new_n) in &note_diffs {
            if !thread_cells.contains(&pos)
                && let Some(n) = new_n
                && let Err(msg) =
                    Self::validate_thread_limits(0, &[n.text.as_str()], &[n.author.as_str()])
            {
                self.status = msg.clone();
                return (
                    format!("管理批注被拒绝：{msg}"),
                    json!({"ok": false, "error": msg}),
                );
            }
        }
        for &(_, ref old_t, ref new_t) in &thread_diffs {
            if let Some(tc) = new_t {
                let texts: Vec<&str> = tc.entries.iter().map(|e| e.text.as_str()).collect();
                let authors: Vec<&str> = tc.entries.iter().map(|e| e.author.as_str()).collect();
                if let Err(msg) = Self::validate_thread_limits(tc.entries.len(), &texts, &authors) {
                    self.status = msg.clone();
                    return (
                        format!("管理批注被拒绝：{msg}"),
                        json!({"ok": false, "error": msg}),
                    );
                }
            }
            if !self.thread_edit_fits(old_t.as_ref(), new_t.as_ref()) {
                let msg = self.status.clone();
                return (
                    format!("管理批注被拒绝：{msg}"),
                    json!({"ok": false, "error": msg}),
                );
            }
        }

        let mut unsent_cells: Vec<String> = Vec::new();
        let mut unsent_set: std::collections::HashSet<(u32, u32)> =
            std::collections::HashSet::new();
        if !note_diffs.is_empty() || !thread_diffs.is_empty() {
            let delegated_scope = self
                .net
                .is_some()
                .then(crate::collab_session::scoped_delegated_pre_broadcast_meta);
            // Colleagues already have every cell sent before a failure: keep exactly those
            // locally and drop the rest, so that all copies stay the same.
            let unsent = self.send_comment_diffs_ordered(si, &note_diffs, &thread_diffs, true);
            unsent_set = unsent.iter().copied().collect();
            unsent_cells = unsent.iter().map(|&(r, c)| cell_name(r, c)).collect();
            note_diffs.retain(|(pos, _, _)| !unsent.contains(pos));
            thread_diffs.retain(|(pos, _, _)| !unsent.contains(pos));
            if note_diffs.is_empty() && thread_diffs.is_empty() {
                drop(delegated_scope);
                let msg = "批注未能同步到协作成员，已撤回本地修改".to_owned();
                self.status = msg.clone();
                return (
                    format!("管理批注失败：{msg}"),
                    json!({"ok": false, "error": msg}),
                );
            }
            self.wb.apply_comment_diffs(si, &note_diffs, &thread_diffs);
            for key in removed.into_iter().filter(|key| !unsent.contains(&(key.row, key.col))) {
                self.doc.comments.pinned_comments.remove(&(sheet_id, key));
                self.doc.comments.comment_card_offsets.remove(&(sheet_id, key));
                self.doc.comments.hidden_in_show_all.remove(&(sheet_id, key));
            }
            let focus = (si, unique_coords[0].0, unique_coords[0].1);
            self.commit_meta_tx(
                "AI 管理批注",
                focus,
                sheetcore::undo::MetaEdit {
                    sheet: si,
                    notes: note_diffs,
                    threads: thread_diffs,
                    ..Default::default()
                },
                sheetcore::tx::RecalcScope::None,
                false,
                Vec::new(),
            );
            drop(delegated_scope);
        }

        if !pin_plan.is_empty() {
            for key in pin_plan.pin {
                if !unsent_set.contains(&(key.row, key.col)) {
                    let sh = self.wb.sheet(si);
                    if sh.notes.contains_key(&key) || sh.threads.contains_key(&key) {
                        self.doc.comments.pinned_comments.insert((sheet_id, key));
                        self.doc.comments.hidden_in_show_all.remove(&(sheet_id, key));
                    }
                }
            }
            for key in pin_plan.unpin {
                if !unsent_set.contains(&(key.row, key.col)) {
                    self.doc.comments.pinned_comments.remove(&(sheet_id, key));
                }
            }
        }

        let sh_name = self.wb.sheet(si).name.clone();
        if !unsent_cells.is_empty() {
            let msg = format!(
                "部分批注未能同步到协作成员，以下单元格未修改：{}",
                unsent_cells.join("、")
            );
            self.status = msg.clone();
            return (
                format!("管理批注：{sh_name}（部分生效）"),
                json!({
                    "ok": true,
                    "partial": true,
                    "sheet": sh_name,
                    "not_applied_cells": unsent_cells,
                    "warning": msg,
                    "errors": errors,
                }),
            );
        }
        let log = format!("管理批注：{sh_name}（生效 {applied} 项，跳过 {skipped} 项）");
        (
            log,
            json!({
                "ok": errors.is_empty() || applied > 0,
                "sheet": sh_name,
                "applied": applied,
                "skipped": skipped,
                "errors": errors,
            }),
        )
    }

    fn ai_submit_sheet_tab(
        &mut self,
        tab: sheetcore::tx::SheetTabIntent,
        name: &str,
        label: String,
        error: &str,
    ) -> (String, JsonValue) {
        let submitted = if self.net.is_some() {
            self.submit_sheet_tab_intent_in_room(tab, None).map(Some)
        } else {
            let focus = (self.sheet_idx, self.sel.0, self.sel.1);
            self.execute_local_tx(sheetcore::tx::TxIntent::from_sheet_tab(tab), None, focus)
                .map(|_| None)
        };
        match submitted {
            Ok(Some(id)) => (label, json!({"pending_room_tx":id, "sheet":name})),
            Ok(None) => (label, json!({"ok":true, "sheet":name})),
            Err(err) => {
                let reason = if matches!(err, sheetcore::tx::TxError::CollabRejected) {
                    self.status.as_str()
                } else {
                    error
                };
                ("工作表操作失败".into(), json!({"ok":false,"error":reason}))
            }
        }
    }

    fn tool_manage_sheet(&mut self, args: &JsonValue) -> (String, JsonValue) {
        // Neither the permission check nor switching sheets may commit a user's
        // draft inside the AI tool's undo checkpoint.
        if self.editing.is_some() || self.editor.dv_alert.is_some() {
            let reason = "正在编辑单元格，已保留当前输入，工作表操作未执行";
            return (reason.into(), json!({"ok":false,"error":reason}));
        }
        let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let name = args.get("name").and_then(|v| v.as_str()).unwrap_or("");
        if name.is_empty() {
            return ("工作表操作失败".into(), json!({"ok": false, "error": "缺少 name"}));
        }
        match op {
            "create" => {
                let name = name.trim();
                if !self.can_change_sheets() {
                    return ("工作簿结构受保护".into(), json!({"ok": false, "error": self.status}));
                }
                self.ai_submit_sheet_tab(
                    sheetcore::tx::SheetTabIntent::Append { sheet: Box::new(sheetcore::model::Sheet::new_blank(name)) },
                    name, format!("新建工作表「{name}」"), "名称无效或已存在",
                )
            }
            "switch" => {
                if let Some(i) = self.resolve_sheet_index(Some(name)) {
                    if !self.switch_sheet_view(i) {
                        return ("切换工作表失败".into(), json!({"ok":false,"error":"目标工作表已隐藏或当前编辑未完成"}));
                    }
                    let name = self.wb.sheet(i).name.as_str();
                    (format!("切换至「{name}」"), json!({"ok": true, "sheet": name}))
                } else {
                    ("切换工作表失败".into(), json!({"ok": false, "error": "未找到工作表"}))
                }
            }
            "rename" => {
                if !self.can_change_sheets() {
                    return ("重命名失败".into(), json!({"ok": false, "error": self.status}));
                }
                let new_name = args.get("new_name").and_then(|v| v.as_str()).unwrap_or("").trim();
                let Some(i) = self.resolve_sheet_index(Some(name)) else {
                    return ("重命名失败".into(), json!({"ok": false, "error": "未找到工作表"}));
                };
                let name = self.wb.sheet(i).name.clone();
                self.ai_submit_sheet_tab(
                    sheetcore::tx::SheetTabIntent::Rename { index: i, name: new_name.to_string() },
                    new_name, format!("重命名「{name}」→「{new_name}」"), "目标名称无效或重名",
                )
            }
            "delete" => {
                if !self.can_change_sheets() {
                    return ("删除工作表失败".into(), json!({"ok": false, "error": self.status}));
                }
                let Some(i) = self.resolve_sheet_index(Some(name)) else {
                    return ("删除工作表失败".into(), json!({"ok": false, "error": "未找到工作表"}));
                };
                let visible_others = self
                    .wb
                    .sheets
                    .iter()
                    .enumerate()
                    .filter(|&(idx, s)| idx != i && !s.is_hidden())
                    .count();
                if visible_others == 0 {
                    return ("删除工作表失败".into(), json!({"ok": false, "error": "工作簿至少需要保留一张可见工作表"}));
                }
                let cur_name = self.wb.sheet(i).name.clone();
                self.ai_submit_sheet_tab(
                    sheetcore::tx::SheetTabIntent::Delete { index: i },
                    &cur_name,
                    format!("删除工作表「{cur_name}」"),
                    "无法删除该工作表",
                )
            }
            "duplicate" | "copy" => {
                if !self.can_change_sheets() {
                    return ("复制工作表失败".into(), json!({"ok": false, "error": self.status}));
                }
                let Some(i) = self.resolve_sheet_index(Some(name)) else {
                    return ("复制工作表失败".into(), json!({"ok": false, "error": "未找到工作表"}));
                };
                let src_name = self.wb.sheet(i).name.clone();
                let target_name = args
                    .get("new_name")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        let mut n = 2usize;
                        loop {
                            let suffix = format!(" ({n})");
                            let max_base = 31usize.saturating_sub(suffix.chars().count());
                            let base: String = src_name.chars().take(max_base).collect();
                            let cand = format!("{base}{suffix}");
                            if !self
                                .wb
                                .sheets
                                .iter()
                                .any(|s| s.name.eq_ignore_ascii_case(&cand))
                            {
                                break cand;
                            }
                            n += 1;
                        }
                    });
                self.ai_submit_sheet_tab(
                    sheetcore::tx::SheetTabIntent::Duplicate {
                        from: i,
                        to: i + 1,
                        name: target_name.clone(),
                    },
                    &target_name,
                    format!("复制工作表「{src_name}」→「{target_name}」"),
                    "复制工作表失败或目标名称无效/重名",
                )
            }
            "move" => {
                if !self.can_change_sheets() {
                    return ("移动工作表失败".into(), json!({"ok": false, "error": self.status}));
                }
                let Some(i) = self.resolve_sheet_index(Some(name)) else {
                    return ("移动工作表失败".into(), json!({"ok": false, "error": "未找到工作表"}));
                };
                let Some(to) = args
                    .get("to_index")
                    .and_then(|v| v.as_u64())
                    .and_then(|v| usize::try_from(v).ok())
                    .or_else(|| {
                        args.get("position")
                            .and_then(|v| v.as_u64())
                            .and_then(|v| usize::try_from(v).ok())
                            .map(|p| p.saturating_sub(1))
                    })
                else {
                    return ("移动工作表失败".into(), json!({"ok": false, "error": "缺少 to_index 或 position"}));
                };
                if to >= self.wb.sheets.len() {
                    return (
                        "移动工作表失败".into(),
                        json!({"ok": false, "error": format!("目标位置 {to} 超出工作表数量 {}", self.wb.sheets.len())}),
                    );
                }
                let cur_name = self.wb.sheet(i).name.clone();
                if i == to {
                    return (format!("工作表「{cur_name}」已在目标位置"), json!({"ok": true, "sheet": cur_name, "changed": false}));
                }
                self.ai_submit_sheet_tab(
                    sheetcore::tx::SheetTabIntent::Move { from: i, to },
                    &cur_name,
                    format!("移动工作表「{cur_name}」至第 {} 位", to + 1),
                    "移动工作表失败",
                )
            }
            "hide" | "unhide" | "show" | "very_hidden" => {
                if !self.can_change_sheets() {
                    return ("调整工作表可见性失败".into(), json!({"ok": false, "error": self.status}));
                }
                let Some(i) = self.resolve_sheet_index(Some(name)) else {
                    return ("调整工作表可见性失败".into(), json!({"ok": false, "error": "未找到工作表"}));
                };
                let visibility = match op {
                    "hide" => sheetcore::model::SheetVisibility::Hidden,
                    "very_hidden" => sheetcore::model::SheetVisibility::VeryHidden,
                    _ => sheetcore::model::SheetVisibility::Visible,
                };
                if visibility != sheetcore::model::SheetVisibility::Visible {
                    let visible_others = self
                        .wb
                        .sheets
                        .iter()
                        .enumerate()
                        .filter(|&(idx, s)| idx != i && !s.is_hidden())
                        .count();
                    if visible_others == 0 {
                        return ("隐藏工作表失败".into(), json!({"ok": false, "error": "工作簿至少需要保留一张可见工作表"}));
                    }
                }
                let cur_name = self.wb.sheet(i).name.clone();
                let verb = match visibility {
                    sheetcore::model::SheetVisibility::Visible => "取消隐藏",
                    sheetcore::model::SheetVisibility::Hidden => "隐藏",
                    sheetcore::model::SheetVisibility::VeryHidden => "深度隐藏",
                };
                self.ai_submit_sheet_tab(
                    sheetcore::tx::SheetTabIntent::Visibility { index: i, visibility },
                    &cur_name,
                    format!("{verb}工作表「{cur_name}」"),
                    "调整工作表可见性失败",
                )
            }
            "tab_color" => {
                if self.doc.collab.room_lost {
                    return ("设置标签色失败".into(), json!({"ok": false, "error": "协作连接中断，重连后再修改标签颜色"}));
                }
                if self.wb.protection.as_ref().is_some_and(|p| p.lock_structure) {
                    return ("设置标签色失败".into(), json!({"ok": false, "error": "工作簿结构受保护，无法修改标签颜色"}));
                }
                let Some(i) = self.resolve_sheet_index(Some(name)) else {
                    return ("设置标签色失败".into(), json!({"ok": false, "error": "未找到工作表"}));
                };
                let color_val = args.get("tab_color").or_else(|| args.get("color_hex"));
                let after = match color_val {
                    None | Some(JsonValue::Null) => None,
                    Some(JsonValue::String(s))
                        if s.trim().is_empty() || s.eq_ignore_ascii_case("none") =>
                    {
                        None
                    }
                    Some(JsonValue::String(s)) => match parse_hex_rgb(s) {
                        Some(rgb) => Some(rgb),
                        None => {
                            return ("设置标签色失败".into(), json!({"ok": false, "error": "tab_color 应为 #RRGGBB 或 null"}));
                        }
                    },
                    Some(_) => {
                        return ("设置标签色失败".into(), json!({"ok": false, "error": "tab_color 应为 #RRGGBB 或 null"}));
                    }
                };
                let cur_name = self.wb.sheet(i).name.clone();
                let before = self.wb.sheet(i).tab_color;
                match self.commit_peer_eq_meta(
                    i,
                    format!("AI 设置工作表「{cur_name}」标签颜色"),
                    sheetcore::sync::SheetMetaKind::TabColor { before, after },
                ) {
                    Ok(changed) => (
                        format!("设置「{cur_name}」标签颜色"),
                        json!({"ok": true, "sheet": cur_name, "changed": changed}),
                    ),
                    Err(err) => ("设置标签色失败".into(), json!({"ok": false, "error": err})),
                }
            }
            _ => ("工作表操作失败".into(), json!({"ok": false, "error": "未知 op"})),
        }
    }

    pub(crate) fn tool_inspect_sheet_objects(&self, args: &JsonValue) -> (String, JsonValue) {
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return (
                "读取工作表对象失败".into(),
                json!({"ok": false, "error": "未找到指定工作表"}),
            );
        };
        let kinds = match sheet_objects_read::parse_object_kinds(args) {
            Ok(k) => k,
            Err(err) => {
                return (
                    "读取工作表对象失败".into(),
                    json!({"ok": false, "error": err}),
                );
            }
        };
        let val = sheet_objects_read::inspect_sheet_objects(&self.wb, si, kinds.as_deref());
        let sh_name = self.wb.sheet(si).name.as_str();
        (format!("读取工作表对象与元数据 · {sh_name}"), val)
    }

    /// Whether the room cannot carry a change to data validations.
    fn ai_validation_sync_blocked(&self) -> bool {
        (self.net.is_some() || self.doc.collab.room_lost)
            && self.net.as_ref().is_none_or(|net| !net.supports_validation_sync())
    }

    /// Queued behind an earlier edit, a room edit could wait forever: a rejected front item
    /// stays until the user resolves it.
    fn ai_room_queue_busy(&self, what: &str) -> Option<String> {
        (self.net.is_some() && !self.doc.collab.shift_intro.conditional_queue.is_empty())
            .then(|| format!("之前的协作编辑尚未确认，请先处理后再{what}"))
    }

    /// The checks before a paste-like edit runs. The preview makes them too, so an edit that
    /// would be refused never asks for approval.
    fn ai_check_sheet_paste(
        &mut self,
        intent: &sheetcore::tx::SheetPasteIntent,
        label: &str,
        edit_formats: bool,
    ) -> Result<crate::tx_exec::AccessRequirements, String> {
        if self.doc.collab.room_lost {
            return Err("协作连接中断，重连后再执行该表格操作".into());
        }
        if let Some(reason) = self.ai_room_queue_busy("执行该表格操作") {
            return Err(reason);
        }
        if !intent.hyperlinks.is_empty()
            && self
                .wb
                .sheet(intent.sheet)
                .protection
                .as_ref()
                .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::InsertHyperlinks))
        {
            return Err("受保护工作表禁止插入或修改超链接".into());
        }
        if !intent.threads.is_empty() && !self.thread_change_allowed(true) {
            return Err(if self.status.is_empty() {
                "当前协作会话不支持修改线程批注".into()
            } else {
                self.status.clone()
            });
        }
        if intent.dv.is_some() && self.ai_validation_sync_blocked() {
            return Err(AI_VALIDATION_SYNC_REFUSAL.into());
        }
        let mut req = crate::tx_exec::AccessRequirements::for_sheet(intent.sheet);
        if let Some((ref removed, ref added)) = intent.merges {
            for &r in removed.iter().chain(added.iter()) {
                req.content_rects.push(r);
                req.format_cell_rects.push(r);
            }
        }
        for w in &intent.writes {
            if w.cell.is_some() {
                req.content_cells.push((w.row, w.col));
            }
            if w.style.is_some() || !matches!(w.rich, sheetcore::tx::PasteRichWrite::Preserve) {
                req.format_cell_coords.push((w.row, w.col));
            }
        }
        for &(pos, _) in &intent.hyperlinks {
            req.content_cells.push(pos);
        }
        for &(pos, _) in &intent.notes {
            req.content_cells.push(pos);
            req.edit_objects = true;
        }
        for &(pos, _) in &intent.threads {
            req.content_cells.push(pos);
            req.edit_objects = true;
        }
        if edit_formats {
            req.format_cells = true;
        }
        self.ai_preflight(&req, label)?;
        Ok(req)
    }

    fn ai_preflight(
        &mut self,
        req: &crate::tx_exec::AccessRequirements,
        label: &str,
    ) -> Result<(), String> {
        self.status.clear();
        self.preflight_access(req, label).map_err(|err| {
            if self.status.is_empty() { err.message().to_owned() } else { self.status.clone() }
        })
    }

    /// Splitting moves everything right of the column, so access covers that whole area and
    /// formulas elsewhere that follow the move, as in the ribbon command.
    fn ai_check_split(
        &mut self,
        si: usize,
        split: &sheetcore::data_tools::SplitPastePlan,
    ) -> Result<(), String> {
        let Some(area) = split.expanded_rect else {
            return Err("选区内没有可分列的数据".into());
        };
        if self.rect_overlaps_any_pivot(si, area) {
            return Err("分列目标区域包含数据透视表，无法执行".into());
        }
        let mut req =
            crate::tx_exec::AccessRequirements::for_sheet(si).with_content_rect(area);
        if split.has_style_or_rich_change {
            req = req.with_format_cells();
        }
        self.ai_preflight(&req, "分列")?;
        self.status.clear();
        if !self.preflight_formula_observers("分列", |wb| split.observer_cells(wb)) {
            return Err(if self.status.is_empty() {
                "分列会改写受保护或已锁定的公式，已取消".into()
            } else {
                self.status.clone()
            });
        }
        Ok(())
    }

    /// Flash fill plan, checked against data validation like the ribbon command.
    fn ai_plan_flash_fill(
        &self,
        si: usize,
        rect: (u32, u32, u32, u32),
    ) -> Result<(sheetcore::tx::SheetPasteIntent, String), String> {
        ai_objects_ops::plan_flash_fill(&self.wb, si, rect, |plan| {
            let notices = self.validate_flash_fill_in(si, std::slice::from_ref(plan), false)?;
            Ok((!notices.cells.is_empty()).then(|| {
                format!("；{} 格不符合数据验证：{}", notices.cells.len(), notices.first_message)
            }))
        })
    }

    fn ai_commit_sheet_paste_helper(
        &mut self,
        intent: sheetcore::tx::SheetPasteIntent,
        label: &str,
        focus: (usize, u32, u32),
        edit_formats: bool,
    ) -> Result<(bool, Option<u64>), String> {
        let req = self.ai_check_sheet_paste(&intent, label, edit_formats)?;
        let queued_before = self.last_forward_paste_tx();
        match self.execute_sheet_paste_edit(intent, &req, label, focus) {
            Ok(crate::tx_exec::ValuesBatchOutcome::Committed(_)) => Ok((true, None)),
            Ok(crate::tx_exec::ValuesBatchOutcome::NoOp) => Ok((false, None)),
            Ok(crate::tx_exec::ValuesBatchOutcome::QueuedInRoom) => {
                let id = self.last_forward_paste_tx().filter(|&x| Some(x) != queued_before);
                Ok((true, id))
            }
            Err(sheetcore::tx::TxError::CollabRejected | sheetcore::tx::TxError::WriteBlocked) => {
                Err(if self.status.is_empty() {
                    "操作被工作表保护或协作锁拒绝".into()
                } else {
                    self.status.clone()
                })
            }
            Err(err) => Err(err.message().to_owned()),
        }
    }

    fn ai_commit_cell_batch_helper(
        &mut self,
        intent: sheetcore::tx::CellBatchIntent,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, String> {
        if intent.is_empty() {
            return Ok(false);
        }
        match self.execute_cell_batch_edit(intent, label, focus) {
            Ok(outcome) => Ok(outcome.entry_id != 0),
            Err(sheetcore::tx::TxError::CollabRejected | sheetcore::tx::TxError::WriteBlocked) => {
                Err(if self.status.is_empty() {
                    "操作被工作表保护或协作锁拒绝".into()
                } else {
                    self.status.clone()
                })
            }
            Err(err) => Err(err.message().to_owned()),
        }
    }

    pub(super) fn tool_ai_hyperlinks(&mut self, sheet: Option<&str>, ops: &[JsonValue]) -> (String, JsonValue) {
        if self.doc.collab.room_lost {
            return ("超链接操作失败".into(), json!({"ok": false, "error": "协作连接中断，重连后再管理超链接"}));
        }
        let Some(si) = self.resolve_sheet_index(sheet) else {
            return ("超链接操作失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        if self
            .wb
            .sheet(si)
            .protection
            .as_ref()
            .is_some_and(|p| !p.can(sheetcore::protection::ProtOp::InsertHyperlinks))
        {
            return ("超链接操作失败".into(), json!({"ok": false, "error": "受保护工作表禁止插入或修改超链接"}));
        }
        let (intent, _meta, summary) = match ai_objects_ops::plan_hyperlinks_paste(&self.wb, si, ops) {
            Ok(v) => v,
            Err(e) => return ("超链接操作失败".into(), json!({"ok": false, "error": e})),
        };
        let focus = intent
            .hyperlinks
            .first()
            .map(|&((r, c), _)| (si, r, c))
            .unwrap_or((si, 0, 0));
        match self.ai_commit_sheet_paste_helper(intent, "AI 管理超链接", focus, false) {
            Ok((changed, Some(tx_id))) => (summary.clone(), json!({"ok": true, "pending_room_tx": tx_id, "pending_conditional_paste": true, "summary": summary, "changed": changed})),
            Ok((changed, None)) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": changed})),
            Err(e) => ("超链接操作失败".into(), json!({"ok": false, "error": e})),
        }
    }

    pub(super) fn tool_ai_table(&mut self, sheet: Option<&str>, range: &str, spec: &JsonValue) -> (String, JsonValue) {
        if self.doc.collab.room_lost {
            return ("超级表操作失败".into(), json!({"ok": false, "error": "协作连接中断，重连后再管理超级表"}));
        }
        let Some(si) = self.resolve_sheet_index(sheet) else {
            return ("超级表操作失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        let rect = if range.trim().is_empty() {
            if si == self.sheet_idx {
                self.sel_rect()
            } else {
                (0, 0, 0, 0)
            }
        } else {
            match checked_ai_range(range) {
                Some(r) => r,
                None => return ("超级表操作失败".into(), json!({"ok": false, "error": "range 格式无效"})),
            }
        };
        let (intents, summary) = match ai_objects_ops::plan_table_intents(&self.wb, si, rect, spec) {
            Ok(v) => v,
            Err(e) => return ("超级表操作失败".into(), json!({"ok": false, "error": e})),
        };
        if self.net.is_some() && intents.len() > 1 {
            return (
                "超级表操作失败".into(),
                json!({"ok": false, "error": "协作模式下超级表请每次只提交单项修改（例如分开修改样式与汇总行）"}),
            );
        }
        let mut any_changed = false;
        for intent in intents {
            match self.execute_table_intent_tracked(intent) {
                Ok((_, Some(tx_id))) => {
                    return (
                        summary.clone(),
                        json!({"ok": true, "pending_room_tx": tx_id, "pending_canvas_objects": true, "summary": summary}),
                    );
                }
                Ok((changed, None)) => any_changed |= changed,
                Err(e) => return ("超级表操作失败".into(), json!({"ok": false, "error": e})),
            }
        }
        (summary.clone(), json!({"ok": true, "summary": summary, "changed": any_changed}))
    }

    pub(super) fn tool_ai_canvas_patch(
        &mut self,
        si: usize,
        patch: sheetcore::tx::CanvasObjectsPatch,
        label: &str,
        summary: String,
    ) -> (String, JsonValue) {
        if self.doc.collab.room_lost {
            return (
                format!("{label}失败"),
                json!({"ok": false, "error": "协作连接中断，重连后再编辑图形或图片"}),
            );
        }
        if self.wb.sheet(si).protection.as_ref().is_some_and(|p| !p.can(sheetcore::protection::ProtOp::EditObjects)) {
            return (format!("{label}失败"), json!({"ok": false, "error": "受保护工作表禁止编辑图形或对象"}));
        }
        if self.net.is_some() {
            match self.submit_canvas_objects_in_room(patch) {
                Ok(tx_id) => {
                    return (
                        summary.clone(),
                        json!({"ok": true, "pending_room_tx": tx_id, "pending_canvas_objects": true, "summary": summary}),
                    );
                }
                Err(err) => return (format!("{label}失败"), json!({"ok": false, "error": err})),
            }
        }
        let focus = (si, self.sel.0, self.sel.1);
        match self.execute_local_tx(
            sheetcore::tx::TxIntent::CanvasObjects {
                patch: Arc::new(patch),
                forward: true,
            },
            Some(label.to_owned()),
            focus,
        ) {
            Ok(_) => (summary.clone(), json!({"ok": true, "summary": summary})),
            Err(sheetcore::tx::TxError::NoOp) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": false})),
            Err(err) => (format!("{label}失败"), json!({"ok": false, "error": err.message()})),
        }
    }

    pub(super) fn tool_ai_shape(&mut self, sheet: Option<&str>, spec: &JsonValue) -> (String, JsonValue) {
        let Some(si) = self.resolve_sheet_index(sheet) else {
            return ("形状操作失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        let (patch, summary) = match ai_objects_ops::plan_shape_canvas_patch(&self.wb, si, spec) {
            Ok(v) => v,
            Err(e) => return ("形状操作失败".into(), json!({"ok": false, "error": e})),
        };
        self.tool_ai_canvas_patch(si, patch, "AI 管理形状", summary)
    }

    pub(super) fn tool_ai_manage_images(&mut self, sheet: Option<&str>, spec: &JsonValue) -> (String, JsonValue) {
        let Some(si) = self.resolve_sheet_index(sheet) else {
            return ("图片管理失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        let op = match crate::ai_runtime::patch::spec_action(spec)
            .and_then(|op| op.ok_or_else(|| ai_objects_ops::IMAGE_ACTION_MISSING.to_owned()))
        {
            Ok(op) => op,
            Err(e) => return ("图片管理失败".into(), json!({"ok": false, "error": e})),
        };
        match op.as_str() {
            "delete" => {
                let (patch, summary) = match ai_objects_ops::plan_delete_picture_canvas_patch(&self.wb, si, spec) {
                    Ok(v) => v,
                    Err(e) => return ("删除图片失败".into(), json!({"ok": false, "error": e})),
                };
                self.tool_ai_canvas_patch(si, patch, "AI 删除浮动图片", summary)
            }
            other => (
                "图片管理失败".into(),
                json!({"ok": false, "error": format!("不支持的图片管理操作：{other}（当前支持 delete）")}),
            ),
        }
    }

    pub(super) fn tool_ai_sparkline(&mut self, sheet: Option<&str>, spec: &JsonValue) -> (String, JsonValue) {
        if self.doc.collab.room_lost {
            return ("迷你图操作失败".into(), json!({"ok": false, "error": "协作连接中断，重连后再管理迷你图"}));
        }
        let Some(si) = self.resolve_sheet_index(sheet) else {
            return ("迷你图操作失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        if self.wb.sheet(si).protection.as_ref().is_some_and(|p| !p.can(sheetcore::protection::ProtOp::EditObjects)) {
            return ("迷你图操作失败".into(), json!({"ok": false, "error": "受保护工作表禁止编辑迷你图"}));
        }
        let (kind, summary) = match ai_objects_ops::plan_sparklines_meta(&self.wb, si, spec) {
            Ok(v) => v,
            Err(e) => return ("迷你图操作失败".into(), json!({"ok": false, "error": e})),
        };
        match self.commit_peer_eq_meta(si, "AI 管理迷你图", kind) {
            Ok(changed) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": changed})),
            Err(e) => ("迷你图操作失败".into(), json!({"ok": false, "error": e})),
        }
    }

    pub(super) fn tool_ai_defined_names(&mut self, ops: &[JsonValue]) -> (String, JsonValue) {
        if self.doc.collab.room_lost {
            return ("名称管理器操作失败".into(), json!({"ok": false, "error": "协作连接中断，重连后再管理定义名称"}));
        }
        if self.net.is_some() {
            if ops.len() > 1 {
                return (
                    "名称管理器操作失败".into(),
                    json!({"ok": false, "error": "协作模式下名称管理器每次仅支持提交单项修改，请拆分提交"}),
                );
            }
            let Some(op) = ops.first() else {
                return ("名称管理器操作失败".into(), json!({"ok": false, "error": "ops 不能为空"}));
            };
            let (intent, summary) = match ai_objects_ops::plan_defined_name_intent(&self.wb, op) {
                Ok(v) => v,
                Err(e) => return ("名称管理器操作失败".into(), json!({"ok": false, "error": e})),
            };
            return match self.request_room_defined_names_tracked(intent) {
                Ok(Some(tx_id)) => (
                    summary.clone(),
                    json!({"ok": true, "pending_room_tx": tx_id, "pending_canvas_objects": true, "summary": summary}),
                ),
                Ok(None) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": false})),
                Err(err) => {
                    let msg = if matches!(err, sheetcore::tx::TxError::CollabRejected) && !self.status.is_empty() {
                        self.status.clone()
                    } else {
                        err.message().to_owned()
                    };
                    ("名称管理器操作失败".into(), json!({"ok": false, "error": msg}))
                }
            };
        }
        let mut summaries = Vec::new();
        let mut changed_any = false;
        let focus = (self.sheet_idx, self.sel.0, self.sel.1);
        for op in ops {
            let (intent, summary) = match ai_objects_ops::plan_defined_name_intent(&self.wb, op) {
                Ok(v) => v,
                Err(e) => return ("名称管理器操作失败".into(), json!({"ok": false, "error": e})),
            };
            match self.submit_defined_name_intent(intent, "AI 管理定义名称", focus) {
                Ok(changed) => {
                    changed_any |= changed;
                    summaries.push(summary);
                }
                Err(err) => {
                    let msg = if matches!(err, sheetcore::tx::TxError::CollabRejected) && !self.status.is_empty() {
                        self.status.clone()
                    } else {
                        err.message().to_owned()
                    };
                    return ("名称管理器操作失败".into(), json!({"ok": false, "error": msg}));
                }
            }
        }
        let summary = summaries.join("；");
        (summary.clone(), json!({"ok": true, "summary": summary, "changed": changed_any}))
    }

    pub(super) fn tool_ai_sheet_protection(&mut self, sheet: Option<&str>, spec: &JsonValue) -> (String, JsonValue) {
        if self.doc.collab.room_lost {
            return ("工作表保护操作失败".into(), json!({"ok": false, "error": "协作连接中断，重连后再修改工作表保护"}));
        }
        let Some(si) = self.resolve_sheet_index(sheet) else {
            return ("工作表保护操作失败".into(), json!({"ok": false, "error": "未找到工作表"}));
        };
        let (kind, summary) = match ai_objects_ops::plan_sheet_protection_meta(&self.wb, si, spec) {
            Ok(v) => v,
            Err(e) => return ("工作表保护操作失败".into(), json!({"ok": false, "error": e})),
        };
        match self.commit_peer_eq_meta(si, "AI 工作表保护设置", kind) {
            Ok(changed) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": changed})),
            Err(e) => ("工作表保护操作失败".into(), json!({"ok": false, "error": e})),
        }
    }

    /// Start the whole-row command behind `data_operation`. Large or shared
    /// requests finish later through the pending reorder or the room.
    fn run_ai_reorder(&mut self, si: usize, rect: (u32, u32, u32, u32), args: &JsonValue) -> AiToolOutput {
        let op = args.get("op").and_then(JsonValue::as_str).unwrap_or("");
        let label = match op {
            "sort_asc" => "升序排序",
            "sort_desc" => "降序排序",
            "multi_sort" => "多列排序",
            _ => "删除重复行",
        };
        let fail = |error: String| -> AiToolOutput {
            (format!("{label}未执行"), json!({"ok": false, "error": error})).into()
        };
        if self.tasks.reorder.is_some() {
            return fail("正在计算上一项数据操作，请稍候".into());
        }
        let request = match ai_reorder::AiReorder::parse(self.wb.sheet(si), rect, args) {
            Ok(request) => request,
            Err(error) => return fail(error),
        };
        let queued_before = self.last_forward_paste_tx();
        let generation = self.doc_gen;
        let (styles, cf_book) = request.format_inputs(&self.wb, si);
        {
            let (r1, c1, r2, c2) = rect;
            let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
            match request {
                ai_reorder::AiReorder::Rows { col, asc } => scoped.app.sort_region(rect, col, asc),
                ai_reorder::AiReorder::Keys { keys, header, .. } => scoped.app.run_reorder(
                    rect,
                    crate::data_reorder::Operation::Multi { keys, header, horizontal: false, styles, cf_book },
                ),
                ai_reorder::AiReorder::Dedup { cols, header, .. } => scoped.app.apply_dedup(rect, header, &cols),
            }
        }
        let span = crate::range_label((rect.0, rect.1), (rect.2, rect.3));
        if self.tasks.reorder.is_some() {
            return AiToolOutput::Reordering { op_desc: label.to_string(), range_lbl: span };
        }
        if let Some(id) = self.last_forward_paste_tx()
            && queued_before != Some(id)
        {
            return (format!("{label} {span}"), json!({"pending_room_tx": id})).into();
        }
        let changed = self.doc_gen != generation;
        // An unchanged workbook is a success only when the rows were already in order.
        if !changed && !(self.status.starts_with("已按") || self.status == "没有重复行") {
            return (
                format!("{label} {span} 未执行"),
                json!({"ok": false, "status": self.status}),
            ).into();
        }
        (
            format!("{label} {span}"),
            json!({"ok": true, "status": self.status, "changed": changed}),
        ).into()
    }

    fn tool_data_operation(&mut self, args: &JsonValue) -> AiToolOutput {
        // UI commands can finish a draft and return to its original sheet.
        // Never commit a user's input as part of an AI selection command.
        if self.editing.is_some() || self.editor.dv_alert.is_some() {
            return ("数据操作未执行".into(), json!({"ok": false, "error": "请先完成当前单元格编辑"})).into();
        }
        let Some(si) = self.resolve_sheet_index(args.get("sheet").and_then(|v| v.as_str())) else {
            return ("数据操作失败".into(), json!({"ok": false, "error": "未找到工作表"})).into();
        };
        let op = args.get("op").and_then(|v| v.as_str()).unwrap_or("");
        let queued_before = self.last_forward_paste_tx();
        let has_explicit_range = args
            .get("range")
            .and_then(JsonValue::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let requested = match args.get("range") {
            Some(_) if has_explicit_range => match checked_ai_data_range(args) {
                Some(rect) => rect,
                None => return ("数据操作失败".into(), json!({"ok": false, "error": "range 格式无效"})).into(),
            },
            Some(JsonValue::Null) | None => self.sel_rect(),
            Some(JsonValue::String(_)) if op == "find_replace" => self.sel_rect(),
            Some(_) => return ("数据操作失败".into(), json!({"ok": false, "error": "range 格式无效"})).into(),
        };
        let (r1,c1,r2,c2) = confirmation::data_bounds(self.wb.sheet(si), requested, op);
        let rect = (r1, c1, r2, c2);
        let span = range_label((r1, c1), (r2, c2));
        // Extended data operations routed directly through M6-clean `ai_objects_ops` planners.
        match op {
            "merge_cells" | "merge" | "merge_across" | "merge_contents" | "unmerge_cells"
            | "unmerge" | "unmerge_and_fill" => {
                let mode = match ai_objects_ops::MergeMode::parse(op) {
                    Ok(m) => m,
                    Err(e) => return ("合并操作失败".into(), json!({"ok": false, "error": e})).into(),
                };
                let sep = args.get("separator").and_then(JsonValue::as_str).unwrap_or(" ");
                let (intent, cleared, summary) =
                    match ai_objects_ops::plan_merge_rect_with_sep(&self.wb, si, rect, mode, sep) {
                        Ok(v) => v,
                        Err(e) => return ("合并操作失败".into(), json!({"ok": false, "error": e})).into(),
                    };
                return match self.ai_commit_sheet_paste_helper(intent, "AI 合并单元格", (si, r1, c1), true) {
                    Ok((changed, Some(id))) => (summary.clone(), json!({"ok": true, "pending_room_tx": id, "pending_conditional_paste": true, "cleared": cleared, "changed": changed})).into(),
                    Ok((changed, None)) => (summary.clone(), json!({"ok": true, "summary": summary, "cleared": cleared, "changed": changed})).into(),
                    Err(e) => ("合并操作失败".into(), json!({"ok": false, "error": e})).into(),
                };
            }
            "clear_formats" | "clear_all" => {
                let clear_contents = op == "clear_all";
                let (intent, count) =
                    match ai_objects_ops::plan_clear_formats_or_all(&self.wb, si, rect, clear_contents) {
                        Ok(v) => v,
                        Err(e) => return ("清除失败".into(), json!({"ok": false, "error": e})).into(),
                    };
                let lbl = if clear_contents { "清除全部" } else { "清除格式" };
                return match self.ai_commit_sheet_paste_helper(intent, &format!("AI {lbl}"), (si, r1, c1), true) {
                    Ok((changed, Some(id))) => (format!("{lbl} {span}"), json!({"ok": true, "pending_room_tx": id, "pending_conditional_paste": true, "count": count, "changed": changed})).into(),
                    Ok((changed, None)) => (format!("{lbl} {span}"), json!({"ok": true, "count": count, "changed": changed})).into(),
                    Err(e) => (format!("{lbl}失败"), json!({"ok": false, "error": e})).into(),
                };
            }
            op if ai_reorder::is_reorder(op) => return self.run_ai_reorder(si, rect, args),
            "text_to_columns" => {
                let (split, summary) =
                    match ai_objects_ops::plan_text_to_columns_paste(&self.wb, si, rect, args)
                        .and_then(|plan| self.ai_check_split(si, &plan.0).map(|()| plan))
                    {
                        Ok(v) => v,
                        Err(e) => return ("分列失败".into(), json!({"ok": false, "error": e})).into(),
                    };
                let formats = split.has_style_or_rich_change;
                return match self.ai_commit_sheet_paste_helper(split.intent, "AI 分列", (si, r1, c1), formats) {
                    Ok((changed, Some(id))) => (summary.clone(), json!({"ok": true, "pending_room_tx": id, "pending_conditional_paste": true, "changed": changed})).into(),
                    Ok((changed, None)) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": changed})).into(),
                    Err(e) => ("分列失败".into(), json!({"ok": false, "error": e})).into(),
                };
            }
            "flash_fill" => {
                let (intent, summary) = match self.ai_plan_flash_fill(si, rect) {
                    Ok(v) => v,
                    Err(e) => return ("智能填充失败".into(), json!({"ok": false, "error": e})).into(),
                };
                return match self.ai_commit_sheet_paste_helper(intent, "AI 智能填充", (si, r1, c1), true) {
                    Ok((changed, Some(id))) => (summary.clone(), json!({"ok": true, "pending_room_tx": id, "pending_conditional_paste": true, "changed": changed})).into(),
                    Ok((changed, None)) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": changed})).into(),
                    Err(e) => ("智能填充失败".into(), json!({"ok": false, "error": e})).into(),
                };
            }
            "find_replace" => {
                let scope = has_explicit_range.then_some(rect);
                let (intent, replaced, summary) =
                    match ai_objects_ops::plan_find_replace(&self.wb, si, scope, args) {
                        Ok(v) => v,
                        Err(e) => return ("查找替换失败".into(), json!({"ok": false, "error": e})).into(),
                    };
                return match self.ai_commit_cell_batch_helper(intent, "AI 查找替换", (si, r1, c1)) {
                    Ok(changed) => (summary.clone(), json!({"ok": true, "summary": summary, "replaced": replaced, "changed": changed})).into(),
                    Err(e) => ("查找替换失败".into(), json!({"ok": false, "error": e})).into(),
                };
            }
            "fill_blanks" => {
                let mode = args.get("fill_mode").or_else(|| args.get("mode")).and_then(JsonValue::as_str).unwrap_or("down");
                let fill_val = args.get("fill_value").or_else(|| args.get("value")).and_then(JsonValue::as_str);
                let (intent, filled, summary) =
                    match ai_objects_ops::plan_fill_blanks(&self.wb, si, rect, mode, fill_val) {
                        Ok(v) => v,
                        Err(e) => return ("填充空白失败".into(), json!({"ok": false, "error": e})).into(),
                    };
                let formats = intent.writes.iter().any(|w| w.style.is_some());
                return match self.ai_commit_sheet_paste_helper(intent, "AI 填充空白", (si, r1, c1), formats) {
                    Ok((changed, Some(id))) => (summary.clone(), json!({"ok": true, "pending_room_tx": id, "pending_conditional_paste": true, "filled": filled, "changed": changed})).into(),
                    Ok((changed, None)) => (summary.clone(), json!({"ok": true, "summary": summary, "filled": filled, "changed": changed})).into(),
                    Err(e) => ("填充空白失败".into(), json!({"ok": false, "error": e})).into(),
                };
            }
            "subtotal" => {
                if self.net.is_some() || self.doc.collab.room_lost {
                    return ("分类汇总失败".into(), json!({"ok": false, "error": "协作模式下暂不支持通过 AI 执行分类汇总，请离线使用或在界面操作"})).into();
                }
                let (intent, summary) = match ai_objects_ops::plan_subtotal_intent(&self.wb, si, rect, args) {
                    Ok(v) => v,
                    Err(e) => return ("分类汇总失败".into(), json!({"ok": false, "error": e})).into(),
                };
                return match self.execute_local_tx(
                    sheetcore::tx::TxIntent::Subtotal(intent),
                    Some("AI 分类汇总".into()),
                    (si, r1, c1),
                ) {
                    Ok(_) => (summary.clone(), json!({"ok": true, "summary": summary})).into(),
                    Err(sheetcore::tx::TxError::NoOp) => (summary.clone(), json!({"ok": true, "summary": summary, "changed": false})).into(),
                    Err(err) => ("分类汇总失败".into(), json!({"ok": false, "error": err.message()})).into(),
                };
            }
            _ => {}
        }
        if op == "merge_same" && self.wb.sheet(si).merges.iter().any(|&(top, left, bottom, right)| {
            top <= r2 && bottom >= r1 && left <= c2 && right >= c1
                && (top < r1 || left < c1 || bottom > r2 || right > c2)
        }) {
            return ("合并失败".into(), json!({"ok": false, "error": "现有合并单元格跨出指定区域"})).into();
        }
        let generation = self.doc_gen;
        let label = {
            let scoped = AiSelectionScope::enter(self, si, r1, c1, r2, c2);
            match op {
                "highlight_duplicates" => {
                    scoped.app.highlight_duplicates();
                    "高亮重复值"
                }
                "merge_same" => {
                    scoped.app.merge_same_cells();
                    "合并相同单元格"
                }
                "clear_contents" => {
                    scoped.app.clear_values();
                    "清除内容"
                }
                _ => {
                    return ("数据操作失败".into(), json!({"ok": false, "error": "不支持的 op"})).into();
                }
            }
        };

        if let Some(id) = self.last_forward_paste_tx()
            && queued_before != Some(id)
        {
            return (format!("{label} {span}"), json!({"pending_room_tx": id})).into();
        }
        if self.doc_gen == generation {
            return (format!("{label} {span} 未执行"), json!({"ok": false, "status": self.status})).into();
        }
        (format!("{label} {span}"), json!({"ok": true, "status": self.status})).into()
    }

    // =====================================================================
    // 右侧 AI 助手悬浮卡片栏（与顶部工具栏、中央表格三卡同构对齐）
    // =====================================================================

    pub(crate) fn draw_ai_panel(&mut self, ctx: &egui::Context) {
        self.ai.ui_ctx = Some(ctx.clone());
        self.ai.sync_sandbox_mounts_for_doc(self.doc_uid);
        self.ai.poll_pending_vision_image_load(self.doc_uid, ctx);
        let mut close_panel = false;
        let mut send_prompt: Option<(String, Option<String>)> = None;
        let mut steer_prompt: Option<String> = None;
        let mut retry_requested = false;
        let mut restore_prompt: Option<String> = None;
        let mut compact_requested = false;
        let mut resume_rollout_path: Option<std::path::PathBuf> = None;
        if !self.ai.busy {
            self.refresh_ai_rollouts();
        }
        let mut tool_approval = None;
        let mut runtime_approval_decision: Option<crate::ai_runtime::protocol::ApprovalDecision> =
            None;
        let mut jump_preview = false;
        let mut undo_requested_idx: Option<usize> = None;
        let mut clear_chat = false;
        let mut pick_ro_files = false;
        let mut pick_ro_mount = false;
        let mut pick_vision_image = false;
        let mut paste_vision_image = false;
        let mut remove_vision_image: Option<usize> = None;
        let mut cancel_vision_image_load = false;
        let mut remove_ro_mount: Option<usize> = None;
        let mut pick_output_dir = false;
        let mut clear_output_dir = false;
        let mut open_exported_file: Option<std::path::PathBuf> = None;
        let mut reveal_exported_file: Option<std::path::PathBuf> = None;
        let mut next_exec_mode: Option<(AiExecutionMode, bool)> = None;
        let mut attach_btn_rect: Option<Rect> = None;
        let mut toggled_attach_this_frame = false;
        if self.ai.busy {
            self.ai.attach_menu_open = false;
            self.ai.confirm_new_chat = false;
        }
        if self.ai.messages.is_empty() {
            self.ai.confirm_new_chat = false;
            self.ai.markdown_cache.clear();
            self.ai.undo_check_cache.clear();
            self.ai.tool_err_count_cache.clear();
            self.ai.user_galley_cache.clear();
        }
        if self.ai.confirm_new_chat && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.ai.confirm_new_chat = false;
        }
        if self.ai.pending_turbo_confirm.is_some() && ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.ai.pending_turbo_confirm = None;
        }
        let pal = crate::theme::palette();

        // 仅在流式生成进行中（且未停留在审批确认卡片、非静态截图模式）驱动动画重绘，空闲/等待审批零 CPU 占用
        let animate_busy =
            self.ai.busy && self.ai.pending_approval.is_none() && !crate::debug_flags::shot();
        if animate_busy {
            ctx.request_repaint_after(std::time::Duration::from_millis(50));
        }
        let anim_t = if animate_busy {
            ctx.input(|i| i.time)
        } else {
            0.0_f64
        };

        ui_kit::side_panel_card("wps_ai_panel", 376.0, 316.0..=520.0)
            .with_header()
            .show(ctx, |ui, _inner_w| {
                let panel_rect = ui.max_rect();
                self.ai.ai_panel_rect = Some(panel_rect);
                ui.spacing_mut().item_spacing = Vec2::ZERO;

                let hit_rect = panel_rect.expand(8.0);
                let clicked_in_ai = ctx.input(|i| {
                    i.pointer.primary_pressed()
                        && i.pointer.interact_pos().is_some_and(|p| hit_rect.contains(p))
                });
                if clicked_in_ai {
                    self.dialogs.data.filter_popup = None;
                    self.finish_edit_for_ai();
                }

                // Keep the draft intact while confirming. On a short screen the
                // full panel is available to the decision, including the header.
                if self.ai.pending_turbo_confirm == Some(PendingTurboConfirm::Composer) {
                    let inset = if panel_rect.height() < 200.0 { 3 } else { 10 };
                    let decision = egui::Frame::NONE.inner_margin(egui::Margin::same(inset))
                        .show(ui, |ui| render_turbo_confirm_banner(
                            ui, pal, "ai_composer_turbo_confirm", self.ai.persisted_exec_mode,
                        )).inner;
                    if let Some(confirmed) = decision {
                        self.ai.pending_turbo_confirm = None;
                        if confirmed {
                            next_exec_mode = Some((AiExecutionMode::Turbo, false));
                        }
                    }
                    return;
                }

                // 1. 悬浮卡片顶部标题栏（复用 ui_kit::side_panel_header，与其它右侧边栏完全同构）
                let round_pill = self.ai.busy.then(|| {
                    if crate::i18n::is_en() {
                        format!("Turn {}", self.ai.round.max(1))
                    } else {
                        format!("第 {} 轮", self.ai.round.max(1))
                    }
                });
                let pill_badge = round_pill
                    .as_deref()
                    .map(|txt| (txt, pal.accent_tint, pal.accent_border(), pal.accent));
                let hdr_rect = ui_kit::side_panel_header(
                    ui,
                    Icon::AiSparkle,
                    pal.accent_tint,
                    pal.accent_border(),
                    pal.brand_ink(),
                    crate::i18n::pick("AI 助手", "AI Assistant"),
                    pill_badge,
                    |ui| {
                        if ui_kit::close_icon_button(
                            ui,
                            crate::i18n::pick("关闭 AI 助手", "Close AI Assistant"),
                        )
                        .clicked()
                        {
                            close_panel = true;
                        }
                        let settings_enabled = !self.ai.busy;
                        let settings_tip = if settings_enabled {
                            crate::i18n::pick("配置模型接口与密钥", "Configure model endpoint and API key")
                        } else {
                            crate::i18n::pick(
                                "AI 正在运行中，请等待完成或点击「停止」后再修改设置",
                                "AI is running; wait or click Stop before changing settings",
                            )
                        };
                        if ai_header_ghost_btn(
                            ui,
                            crate::i18n::pick("设置", "Settings"),
                            self.ai.settings_open,
                            settings_enabled,
                            settings_tip,
                        )
                        .clicked()
                            && settings_enabled
                        {
                            self.ai.settings_open = !self.ai.settings_open;
                            if self.ai.settings_open {
                                self.ai.draft_cfg = self.ai.cfg.clone();
                                self.ai.draft_mode_explicitly_set = false;
                                self.ai.show_key = false;
                                self.ai.settings_error = None;
                                self.ai.advanced_settings_open = false;
                                self.ai.confirm_new_chat = false;
                                if self.ai.draft_cfg.code_backend
                                    == crate::ai_runtime::traits::SandboxBackendKind::OsPython
                                {
                                    let p = self.ai.draft_cfg.python_exe_path.clone();
                                    self.schedule_os_python_probe(&p, 0);
                                }
                            } else {
                                self.ai.draft_mode_explicitly_set = false;
                                if self.ai.pending_turbo_confirm
                                    == Some(PendingTurboConfirm::Settings)
                                {
                                    self.ai.pending_turbo_confirm = None;
                                }
                            }
                        }
                        let has_session = !self.ai.messages.is_empty()
                            || !self.ai.sandbox_mounts.is_empty()
                            || self.ai.sandbox_output_dir.is_some();
                        if has_session {
                            let new_enabled = !self.ai.busy;
                            let new_tip = if new_enabled {
                                crate::i18n::pick(
                                    "清空当前对话并重置上下文与临时挂载目录",
                                    "Clear conversation, context, and temporary mounts",
                                )
                            } else {
                                crate::i18n::pick(
                                    "AI 正在运行中，请等待完成或点击「停止」后再开启新对话",
                                    "AI is running; wait or click Stop before starting a new chat",
                                )
                            };
                            if ai_header_ghost_btn(
                                ui,
                                crate::i18n::pick("新对话", "New Chat"),
                                self.ai.confirm_new_chat,
                                new_enabled,
                                new_tip,
                            )
                            .clicked()
                                && new_enabled
                            {
                                if self.ai.messages.is_empty() {
                                    clear_chat = true;
                                } else {
                                    self.ai.confirm_new_chat = !self.ai.confirm_new_chat;
                                }
                            }
                        }
                    },
                );

                // 1.5 AI 运行/思考中的极光呼吸光带（沿顶帽底边呈现 Indigo->Sky->Emerald 流光，高对比/SC_SHOT 静态化）
                if self.ai.busy {
                    let shimmer_rect = Rect::from_min_max(
                        egui::pos2(hdr_rect.left(), hdr_rect.bottom() - 1.5),
                        egui::pos2(hdr_rect.right(), hdr_rect.bottom() + 1.0),
                    );
                    paint_ai_aurora_shimmer_bar(ui.painter(), shimmer_rect, pal, anim_t);
                }

                // 2. 卡片流画布主体区（微灰底布托起纯白卡片流与底部悬浮输入卡片）
                let Some(mut body_ui) = ui_kit::side_panel_body(ui, panel_rect, hdr_rect) else {
                    return;
                };
                let body_rect = body_ui.max_rect();
                body_ui.spacing_mut().item_spacing = Vec2::ZERO;

                // 1.8 会话运行时工具条（压缩上下文 / 恢复上次会话 / Token 与缓存命中率 / 已记住规则数）
                {
                    let can_compact = !self.ai.busy
                        && self.ai_session_matches_active_doc()
                        && self.ai.runtime_session.is_some()
                        && !self.ai.messages.is_empty();
                    let latest_rollout = (!self.ai.busy && self.ai.messages.is_empty())
                        .then(|| self.ai.available_rollouts.first().cloned())
                        .flatten();
                    let usage = self.ai.token_usage;
                    let has_usage = usage.total_tokens > 0;
                    let has_rules = self.ai.session_approval_count > 0;
                    if !self.ai.settings_open
                        && !self.ai.confirm_new_chat
                        && body_rect.height() >= 220.0
                        && (can_compact || latest_rollout.is_some() || has_usage || has_rules)
                    {
                        egui::Frame::NONE
                            .inner_margin(egui::Margin {
                                left: 10,
                                right: 10,
                                top: 6,
                                bottom: 2,
                            })
                            .show(&mut body_ui, |ui| {
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                    if can_compact
                                        && ui_kit::compact_button(
                                            ui,
                                            crate::i18n::pick("压缩上下文", "Compact"),
                                        )
                                        .on_hover_text(crate::i18n::pick(
                                            "压缩较早的对话与工具轨迹，释放上下文窗口空间",
                                            "Compact older transcript items to free context window",
                                        ))
                                        .clicked()
                                    {
                                        compact_requested = true;
                                    }
                                    if let Some(path) = latest_rollout
                                        && ui_kit::compact_button(
                                            ui,
                                            crate::i18n::pick("恢复上次会话", "Resume Last"),
                                        )
                                        .on_hover_text(crate::i18n::pick(
                                            "从本工作簿最近的 JSONL 会话日志恢复对话与授权规则",
                                            "Resume the most recent persisted JSONL session for this workbook",
                                        ))
                                        .clicked()
                                    {
                                        resume_rollout_path = Some(path);
                                    }
                                    if has_usage {
                                        let tok_txt = if usage.total_tokens >= 1000 {
                                            format!("{:.1}k tok", usage.total_tokens as f64 / 1000.0)
                                        } else {
                                            format!("{} tok", usage.total_tokens)
                                        };
                                        let badge = if usage.cached_input_tokens > 0
                                            && usage.input_tokens > 0
                                        {
                                            let pct = (usage.cached_input_tokens.saturating_mul(100)
                                                / usage.input_tokens.max(1))
                                            .min(100);
                                            format!("{tok_txt} · 缓存 {pct}%")
                                        } else {
                                            tok_txt
                                        };
                                        ui.label(
                                            egui::RichText::new(badge)
                                                .size(11.0)
                                                .color(pal.text_weak),
                                        );
                                    }
                                    if has_rules {
                                        ui.label(
                                            egui::RichText::new(format!(
                                                "已记住 {} 项同类授权",
                                                self.ai.session_approval_count
                                            ))
                                            .size(11.0)
                                            .color(pal.brand_ink()),
                                        );
                                    }
                                });
                            });
                    }
                }

                // 2.0 「新对话」防误触轻量确认条（仅在当前存在对话记录时拦截单次点击）
                if self.ai.confirm_new_chat && !self.ai.busy && !self.ai.messages.is_empty() {
                    let has_ai_edits = self.ai.messages.iter().any(|m| !m.undo_ids.is_empty());
                    let prompt_msg = if has_ai_edits {
                        crate::i18n::pick(
                            "开始新对话？当前对话记录与“撤销本轮表格编辑”按钮将被清空（仍可通过 Ctrl+Z 撤销表格修改）",
                            "Start a new chat? Conversation history and turn undo buttons will be cleared (Ctrl+Z still works).",
                        )
                    } else {
                        crate::i18n::pick(
                            "开始新对话？当前对话记录与已附带的临时文件将被清空（表格修改保留，仍可通过 Ctrl+Z 撤销）",
                            "Start a new chat? Conversation history and attached files will be cleared (sheet edits remain).",
                        )
                    };
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 10,
                            right: 10,
                            top: 8,
                            bottom: 2,
                        })
                        .show(&mut body_ui, |ui| {
                            let banner = egui::Frame::NONE
                                .fill(pal.warn_bg)
                                .stroke(Stroke::new(1.0_f32, pal.warn_border()))
                                .corner_radius(8.0)
                                .shadow(ui_kit::card_shadow(pal, 4, 1))
                                .inner_margin(egui::Margin {
                                    left: 12,
                                    right: 10,
                                    top: 8,
                                    bottom: 8,
                                })
                                .show(ui, |ui| {
                                    ui.set_width((ui.available_width() - 2.0).max(80.0));
                                    ui.spacing_mut().item_spacing.y = 6.0;
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(prompt_msg)
                                                .size(12.0)
                                                .color(pal.text),
                                        )
                                        .wrap(),
                                    );
                                    ui.push_id("ai_new_chat_confirm", |ui| {
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                                            if ui_kit::primary_button(ui, crate::i18n::pick("确认清空", "Confirm Clear")).clicked() {
                                                clear_chat = true;
                                                self.ai.confirm_new_chat = false;
                                            }
                                            if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel")).clicked() {
                                                self.ai.confirm_new_chat = false;
                                            }
                                        });
                                    });
                                });
                            let r = banner.response.rect;
                            ui.painter().rect_filled(
                                Rect::from_min_max(
                                    egui::pos2(r.left() + 1.0, r.top() + 5.0),
                                    egui::pos2(r.left() + 4.0, r.bottom() - 5.0),
                                ),
                                1.5,
                                pal.warn_fg,
                            );
                        });
                }

                // 2a. 可折叠模型设置卡片
                if self.ai.settings_open && !self.ai.busy {
                    let settings_max_h = (body_rect.height() * 0.84).clamp(156.0, 680.0);
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 10,
                            right: 10,
                            top: 8,
                            bottom: 2,
                        })
                        .show(&mut body_ui, |ui| {
                            egui::Frame::NONE
                                .fill(pal.card_bg)
                                .stroke(Stroke::new(1.0_f32, pal.card_border))
                                .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                                .shadow(ui_kit::card_shadow(pal, 6, 2))
                                .inner_margin(egui::Margin::same(12))
                                .show(ui, |ui| {
                                    ui.set_width((ui.available_width() - 2.0).max(80.0));
                                    let scroll_max_h = (settings_max_h - 40.0).max(120.0);
                                    egui::ScrollArea::vertical()
                                        .id_salt("ai_settings_scroll")
                                        .max_height(scroll_max_h)
                                        .auto_shrink([false, true])
                                        .show(ui, |ui| {
                                            ui.set_width(ui.available_width());
                                            ui.spacing_mut().item_spacing.y = 6.0;
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                let (ib, _) = ui.allocate_exact_size(
                                                    Vec2::splat(22.0),
                                                    Sense::hover(),
                                                );
                                                ui.painter().rect(
                                                    ib,
                                                    6.0,
                                                    pal.info_bg,
                                                    Stroke::new(1.0_f32, pal.info_border()),
                                                    egui::StrokeKind::Inside,
                                                );
                                                ui_icons::draw(
                                                    ui.painter(),
                                                    ib.shrink(4.5),
                                                    Icon::PivotOptions,
                                                    pal.brand_ink(),
                                                );
                                                let (st_r, _) = ui.allocate_exact_size(
                                                    Vec2::new(112.0, 22.0),
                                                    Sense::hover(),
                                                );
                                                ui_kit::paint_medium(
                                                    ui.painter(),
                                                    egui::pos2(st_r.left(), st_r.center().y),
                                                    Align2::LEFT_CENTER,
                                                    crate::i18n::pick("模型服务配置", "Model Configuration"),
                                                    13.0,
                                                    pal.text,
                                                );
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        if ai_header_ghost_btn(
                                                            ui,
                                                            crate::i18n::pick("收起", "Close"),
                                                            false,
                                                            true,
                                                            crate::i18n::pick("关闭设置卡片", "Close settings"),
                                                        )
                                                        .clicked()
                                                        {
                                                            self.ai.settings_open = false;
                                                            self.ai.draft_mode_explicitly_set =
                                                                false;
                                                            self.ai.settings_error = None;
                                                            if self.ai.pending_turbo_confirm
                                                                == Some(PendingTurboConfirm::Settings)
                                                            {
                                                                self.ai.pending_turbo_confirm = None;
                                                            }
                                                        }
                                                    },
                                                );
                                            });
                                            let (sdiv, _) = ui.allocate_exact_size(
                                                Vec2::new(ui.available_width(), 1.0),
                                                Sense::hover(),
                                            );
                                            ui.painter().rect_filled(
                                                sdiv,
                                                0.0,
                                                pal.chrome_separator(),
                                            );
                                            if let Some(err) = self.ai.settings_error.as_deref() {
                                                ui_kit::state_banner(
                                                    ui,
                                                    ui_kit::StateKind::Error,
                                                    crate::i18n::pick("配置校验未通过", "Invalid Configuration"),
                                                    err,
                                                );
                                            }
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick("显示名称", "Display Name"))
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            );
                                            ui_kit::text_input(
                                                ui,
                                                &mut self.ai.draft_cfg.display_name,
                                                crate::i18n::pick("AI 助手", "AI Assistant"),
                                            );
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick("接口地址", "Base URL"))
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            )
                                            .on_hover_text(crate::i18n::pick(
                                                "填写兼容 OpenAI 接口规范的模型服务地址，例如 https://.../v1",
                                                "OpenAI-compatible endpoint URL, e.g. https://.../v1",
                                            ));
                                            ui.horizontal(|ui| {
                                                for (name, endpoint) in [
                                                    (crate::i18n::pick("本机 Ollama", "Local Ollama"), "http://127.0.0.1:11434/v1"),
                                                    (crate::i18n::pick("本机 vLLM", "Local vLLM"), "http://127.0.0.1:8000/v1"),
                                                ] {
                                                    if ui_kit::secondary_button(ui, name).clicked()
                                                    {
                                                        self.ai.draft_cfg.display_name =
                                                            name.into();
                                                        self.ai.draft_cfg.provider_id = name.into();
                                                        self.ai.draft_cfg.base_url =
                                                            endpoint.into();
                                                        self.ai.draft_cfg.api_key.clear();
                                                        self.ai
                                                            .draft_cfg
                                                            .trusted_lan_endpoint
                                                            .clear();
                                                        self.ai.draft_cfg.model.clear();
                                                        self.ai.settings_error = None;
                                                    }
                                                }
                                            });
                                            if ui_kit::text_input(
                                                ui,
                                                &mut self.ai.draft_cfg.base_url,
                                                "https://deepseek.hollantex.net/v1",
                                            )
                                            .changed()
                                            {
                                                self.ai.draft_cfg.trusted_lan_endpoint.clear();
                                                self.ai.settings_error = None;
                                                let saved_origin =
                                                    url_origin(&self.ai.cfg.base_url);
                                                let new_origin =
                                                    url_origin(&self.ai.draft_cfg.base_url);
                                                if new_origin.is_some()
                                                    && new_origin != saved_origin
                                                    && !self.ai.cfg.api_key.is_empty()
                                                    && self.ai.draft_cfg.api_key
                                                        == self.ai.cfg.api_key
                                                {
                                                    self.ai.draft_cfg.api_key.clear();
                                                }
                                            }
                                            let draft_url =
                                                self.ai.draft_cfg.base_url.trim().to_owned();
                                            let endpoint = parse_endpoint(&draft_url).ok();
                                            if endpoint
                                                .as_ref()
                                                .is_some_and(ParsedUrl::allows_lan_consent)
                                            {
                                                let mut trusted = self
                                                    .ai
                                                    .draft_cfg
                                                    .trusted_lan_endpoint
                                                    == draft_url;
                                                if ui
                                                    .checkbox(
                                                        &mut trusted,
                                                        crate::i18n::pick(
                                                            "允许向此内网地址发送表格数据并免填 Key",
                                                            "Allow sending workbook data to this LAN endpoint without an API key",
                                                        ),
                                                    )
                                                    .on_hover_text(crate::i18n::pick(
                                                        "HTTP 会在内网明文传送表格内容。授权仅适用于当前地址。DNS 名的所有解析地址都必须是私有 IP。",
                                                        "HTTP sends workbook contents in plaintext on the LAN. Consent applies only to this endpoint; all resolved DNS addresses must be private IPs.",
                                                    ))
                                                    .changed()
                                                {
                                                    self.ai.settings_error = None;
                                                    self.ai.draft_cfg.trusted_lan_endpoint =
                                                        if trusted {
                                                            draft_url.clone()
                                                        } else {
                                                            String::new()
                                                        };
                                                    if trusted
                                                        && endpoint
                                                            .as_ref()
                                                            .is_some_and(|ep| !ep.https)
                                                    {
                                                        self.ai.draft_cfg.api_key.clear();
                                                    }
                                                }
                                            }
                                            ui.label(
                                                egui::RichText::new(crate::i18n::pick("模型名称 / ID", "Model Name / ID"))
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            );
                                            if ui_kit::text_input(
                                                ui,
                                                &mut self.ai.draft_cfg.model,
                                                crate::i18n::pick(
                                                    "填写模型服务中已安装的模型名称或 ID",
                                                    "Model name or ID available on the server",
                                                ),
                                            )
                                            .changed()
                                            {
                                                self.ai.settings_error = None;
                                            }
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::new(8.0, 4.0);
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick("执行模式", "Execution Mode"))
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                );
                                                if let Some(picked) = ai_execution_mode_pill(
                                                    ui,
                                                    egui::Id::new("ai_settings_exec_mode"),
                                                    self.ai.draft_cfg.execution_mode,
                                                    self.ai.persisted_exec_mode,
                                                    0.0,
                                                ) {
                                                    if picked == AiExecutionMode::Turbo {
                                                        self.ai.pending_turbo_confirm =
                                                            Some(PendingTurboConfirm::Settings);
                                                    } else {
                                                        self.ai.draft_cfg.execution_mode = picked;
                                                        self.ai.draft_mode_explicitly_set = true;
                                                        if self.ai.pending_turbo_confirm
                                                            == Some(PendingTurboConfirm::Settings)
                                                        {
                                                            self.ai.pending_turbo_confirm = None;
                                                        }
                                                    }
                                                }
                                            });
                                            if self.ai.pending_turbo_confirm
                                                == Some(PendingTurboConfirm::Settings)
                                            {
                                                if let Some(confirmed) = render_turbo_confirm_banner(
                                                    ui,
                                                    pal,
                                                    "ai_settings_turbo_confirm",
                                                    self.ai.persisted_exec_mode,
                                                ) {
                                                    self.ai.pending_turbo_confirm = None;
                                                    if confirmed {
                                                        self.ai.draft_cfg.execution_mode =
                                                            AiExecutionMode::Turbo;
                                                    }
                                                }
                                            } else if self.ai.draft_cfg.execution_mode
                                                == AiExecutionMode::Turbo
                                            {
                                                let turbo_hint = if crate::i18n::is_en() {
                                                    format!(
                                                        "Skip prompts applies to this session only. On restart, mode reverts to saved \"{}\".",
                                                        ai_mode_ui_label(
                                                            self.ai.persisted_exec_mode
                                                        )
                                                    )
                                                } else {
                                                    format!(
                                                        "跳过确认仅对本次会话生效。重启软件后将自动恢复为已保存的「{}」模式。",
                                                        self.ai.persisted_exec_mode.label()
                                                    )
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(turbo_hint)
                                                            .size(11.0)
                                                            .color(pal.warn_fg),
                                                    )
                                                    .wrap(),
                                                );
                                            } else if self.ai.draft_cfg.execution_mode
                                                != self.ai.persisted_exec_mode
                                            {
                                                let draft_label = ai_mode_ui_label(
                                                    self.ai.draft_cfg.execution_mode,
                                                );
                                                let saved_label =
                                                    ai_mode_ui_label(self.ai.persisted_exec_mode);
                                                let (hint_text, hint_color) =
                                                    if self.ai.draft_mode_explicitly_set {
                                                        let msg = if crate::i18n::is_en() {
                                                            format!(
                                                                "Click Save Settings to save \"{draft_label}\" as the default mode."
                                                            )
                                                        } else {
                                                            format!(
                                                                "点击「保存设置」后将把「{draft_label}」设为默认模式。"
                                                            )
                                                        };
                                                        (msg, pal.accent)
                                                    } else {
                                                        let msg = if crate::i18n::is_en() {
                                                            format!(
                                                                "\"{draft_label}\" is active for this session only (reverts to \"{saved_label}\" on restart). Click \"{draft_label}\" again and save to make it the default."
                                                            )
                                                        } else {
                                                            format!(
                                                                "「{draft_label}」仅对本次会话生效（重启后恢复为「{saved_label}」）。再次点击「{draft_label}」并保存可设为默认模式。"
                                                            )
                                                        };
                                                        (msg, pal.warn_fg)
                                                    };
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(hint_text)
                                                            .size(11.0)
                                                            .color(hint_color),
                                                    )
                                                    .wrap(),
                                                );
                                            }
                                            ui.add_enabled_ui(
                                                self.ai.draft_cfg.execution_mode
                                                    == AiExecutionMode::Confirm,
                                                |ui| {
                                                    ui.checkbox(
                                                        &mut self.ai.draft_cfg.confirm_blank_writes,
                                                        crate::i18n::pick(
                                                            "手动模式下填入空白单元格前也确认",
                                                            "Also confirm before filling blank cells in Manual mode",
                                                        ),
                                                    )
                                                    .on_hover_text(crate::i18n::pick(
                                                        "仅在「手动」模式生效。其他模式会自动执行常规表内写入。",
                                                        "Applies only in Manual mode. Other modes run routine edits automatically.",
                                                    ));
                                                },
                                            );
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick("访问密钥 (API Key)", "API Key"))
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                );
                                                if !self.ai.draft_cfg.has_api_key() {
                                                    ui.label(
                                                        egui::RichText::new(
                                                            if endpoint.as_ref().is_some_and(|ep| {
                                                                is_loopback_host(&ep.host)
                                                                    || (ep.allows_lan_consent()
                                                                        && self
                                                                            .ai
                                                                            .draft_cfg
                                                                            .trusted_lan_endpoint
                                                                            == draft_url)
                                                            }) {
                                                                crate::i18n::pick("（可留空）", "(Optional)")
                                                            } else {
                                                                crate::i18n::pick("（请填写个人密钥）", "(Required)")
                                                            },
                                                        )
                                                        .size(11.0)
                                                        .color(pal.text_weak),
                                                    );
                                                }
                                                if !self.ai.draft_cfg.api_key.is_empty() {
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(
                                                            egui::Align::Center,
                                                        ),
                                                        |ui| {
                                                            if ai_header_ghost_btn(
                                                                ui,
                                                                crate::i18n::pick("清空", "Clear"),
                                                                false,
                                                                true,
                                                                crate::i18n::pick("清空已输入的访问密钥", "Clear API key"),
                                                            )
                                                            .clicked()
                                                            {
                                                                self.ai.draft_cfg.api_key.clear();
                                                                self.ai.settings_error = None;
                                                            }
                                                        },
                                                    );
                                                }
                                            });
                                            if ui_kit::password_input(
                                                ui,
                                                "ai_api_key_pw",
                                                &mut self.ai.draft_cfg.api_key,
                                                crate::i18n::pick("输入访问密钥", "Enter API key"),
                                            )
                                            .changed()
                                            {
                                                self.ai.settings_error = None;
                                            }
                                            // Wire API 协议选择（Auto / Responses / Chat Completions）
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick(
                                                        "接口协议",
                                                        "Wire API",
                                                    ))
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                                );
                                                for (wire, lbl) in [
                                                    (
                                                        crate::ai_runtime::protocol::WireApi::Auto,
                                                        crate::i18n::pick("自动", "Auto"),
                                                    ),
                                                    (
                                                        crate::ai_runtime::protocol::WireApi::Responses,
                                                        "Responses",
                                                    ),
                                                    (
                                                        crate::ai_runtime::protocol::WireApi::ChatCompletions,
                                                        "Chat Completions",
                                                    ),
                                                ] {
                                                    let active = self.ai.draft_cfg.wire_api == wire;
                                                    if ui_kit::compact_toggle_button(ui, lbl, active)
                                                        .clicked()
                                                    {
                                                        self.ai.draft_cfg.wire_api = wire;
                                                    }
                                                }
                                            });
                                            // 推理/思考强度选择（None = 默认 + 7 档 ReasoningEffort）
                                            ui.horizontal(|ui| {
                                                ui.spacing_mut().item_spacing.x = 6.0;
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick(
                                                        "思考强度",
                                                        "Reasoning Effort",
                                                    ))
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                                );
                                                let effort_opts: &[(
                                                    Option<crate::ai_runtime::ReasoningEffort>,
                                                    &str,
                                                )] = if crate::i18n::is_en() {
                                                    &[
                                                        (None, "Default (model decided)"),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::None),
                                                            "Off (none)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Minimal),
                                                            "Minimal (minimal)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Low),
                                                            "Low (low)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Medium),
                                                            "Medium (medium)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::High),
                                                            "High (high)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::XHigh),
                                                            "Extra High (xhigh)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Max),
                                                            "Max (max)",
                                                        ),
                                                    ]
                                                } else {
                                                    &[
                                                        (None, "默认（由模型决定）"),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::None),
                                                            "关闭 (none)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Minimal),
                                                            "极低 (minimal)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Low),
                                                            "低 (low)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Medium),
                                                            "中 (medium)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::High),
                                                            "高 (high)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::XHigh),
                                                            "超高 (xhigh)",
                                                        ),
                                                        (
                                                            Some(crate::ai_runtime::ReasoningEffort::Max),
                                                            "最大 (max)",
                                                        ),
                                                    ]
                                                };
                                                let combo_w = ui.available_width().max(120.0);
                                                ui_kit::combo_box(
                                                    ui,
                                                    "ai_reasoning_effort_combo",
                                                    &mut self.ai.draft_cfg.reasoning_effort,
                                                    effort_opts,
                                                    combo_w,
                                                );
                                            });
                                            ui.add(
                                                egui::Label::new(
                                                    egui::RichText::new(crate::i18n::pick(
                                                        "兼容 Responses API 思维摘要与 DeepSeek 思考模式",
                                                        "Supports Responses API reasoning summaries & DeepSeek thinking",
                                                    ))
                                                    .size(11.0)
                                                    .color(pal.text_muted),
                                                )
                                                .wrap(),
                                            )
                                            .on_hover_text(crate::i18n::pick(
                                                "不支持推理强度或思维摘要参数的接口将自动降级重试，不影响正常对话。",
                                                "Endpoints that do not support reasoning effort or summaries degrade automatically.",
                                            ));
                                            // Python 执行引擎选择（内置 Monty / 本机 Python OS 沙箱）
                                            ui.horizontal_wrapped(|ui| {
                                                ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                                ui.label(
                                                    egui::RichText::new(crate::i18n::pick(
                                                        "沙箱引擎",
                                                        "Sandbox",
                                                    ))
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                                );
                                                for (kind, lbl) in [
                                                    (
                                                        crate::ai_runtime::traits::SandboxBackendKind::Monty,
                                                        crate::i18n::pick("内置 Monty", "Built-in Monty"),
                                                    ),
                                                    (
                                                        crate::ai_runtime::traits::SandboxBackendKind::OsPython,
                                                        crate::i18n::pick("本机 Python OS 沙箱", "Local Python OS Sandbox"),
                                                    ),
                                                ] {
                                                    let active =
                                                        self.ai.draft_cfg.code_backend == kind;
                                                    if ui_kit::compact_toggle_button(ui, lbl, active)
                                                        .clicked()
                                                    {
                                                        self.ai.draft_cfg.code_backend = kind;
                                                        if kind
                                                            == crate::ai_runtime::traits::SandboxBackendKind::OsPython
                                                        {
                                                            let p = self
                                                                .ai
                                                                .draft_cfg
                                                                .python_exe_path
                                                                .clone();
                                                            self.schedule_os_python_probe(&p, 0);
                                                        }
                                                    }
                                                }
                                            });
                                            if self.ai.draft_cfg.code_backend
                                                == crate::ai_runtime::traits::SandboxBackendKind::OsPython
                                            {
                                                let draft_py_path =
                                                    self.ai.draft_cfg.python_exe_path.clone();
                                                let status = self.poll_os_python_probe(
                                                    &draft_py_path,
                                                    ui.ctx(),
                                                );
                                                let (det_txt, det_col) = match status {
                                                    turn::OsPythonProbeStatus::Detecting => (
                                                        crate::i18n::pick(
                                                            "正在检测本机 Python 运行时…",
                                                            "Detecting local Python runtime...",
                                                        )
                                                        .to_owned(),
                                                        pal.text_weak,
                                                    ),
                                                    turn::OsPythonProbeStatus::Ready(Some(rt)) => (
                                                        if crate::i18n::is_en() {
                                                            format!(
                                                                "Detected Python {} ({})",
                                                                rt.version, rt.source
                                                            )
                                                        } else {
                                                            format!(
                                                                "已检测到 Python {}（{}）",
                                                                rt.version, rt.source
                                                            )
                                                        },
                                                        pal.brand_ink(),
                                                    ),
                                                    turn::OsPythonProbeStatus::Ready(None) => (
                                                        crate::i18n::pick(
                                                            "未检测到本机 Python 3.8+ 运行时",
                                                            "No local Python 3.8+ runtime detected",
                                                        )
                                                        .to_owned(),
                                                        pal.warn_fg,
                                                    ),
                                                };
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(det_txt)
                                                            .size(11.0)
                                                            .color(det_col),
                                                    )
                                                    .wrap(),
                                                );
                                                if ui_kit::compact_text_input(
                                                    ui,
                                                    Some(egui::Id::new("ai_python_exe_path")),
                                                    &mut self.ai.draft_cfg.python_exe_path,
                                                    crate::i18n::pick(
                                                        "可选：指定 python.exe 路径（留空自动探测）",
                                                        "Optional python.exe path (auto-detect if blank)",
                                                    ),
                                                )
                                                .changed()
                                                {
                                                    let p =
                                                        self.ai.draft_cfg.python_exe_path.clone();
                                                    self.schedule_os_python_probe(&p, 350);
                                                }
                                                ui.checkbox(
                                                    &mut self.ai.draft_cfg.fallback_to_monty,
                                                    crate::i18n::pick(
                                                        "本机 Python 不可用时自动回退内置 Monty",
                                                        "Fall back to built-in Monty if OS Python is unavailable",
                                                    ),
                                                );
                                            }
                                            ui.checkbox(
                                                &mut self.ai.draft_cfg.enable_rollout,
                                                crate::i18n::pick(
                                                    "保存会话记录（支持恢复上次会话）",
                                                    "Persist session rollout (enables Resume Last)",
                                                ),
                                            );
                                            // 可折叠高级连接设置（默认收起，隔离底层协议开关）
                                            let (adv_r, adv_resp) = ui.allocate_exact_size(
                                                Vec2::new(ui.available_width(), 22.0),
                                                Sense::click(),
                                            );
                                            if adv_resp.hovered() {
                                                ui.painter().rect_filled(adv_r, 4.0, pal.hover);
                                                ui.ctx().set_cursor_icon(
                                                    egui::CursorIcon::PointingHand,
                                                );
                                            }
                                            if self.ai.advanced_settings_open {
                                                ui_kit::caret(
                                                    ui,
                                                    egui::pos2(adv_r.left() + 6.0, adv_r.center().y),
                                                    pal.text_weak,
                                                );
                                            } else {
                                                ui_kit::caret_right(
                                                    ui,
                                                    egui::pos2(adv_r.left() + 6.0, adv_r.center().y),
                                                    pal.text_weak,
                                                );
                                            }
                                            ui.painter().text(
                                                egui::pos2(adv_r.left() + 16.0, adv_r.center().y),
                                                Align2::LEFT_CENTER,
                                                crate::i18n::pick("高级连接设置", "Advanced Settings"),
                                                FontId::proportional(12.0),
                                                pal.text_weak,
                                            );
                                            ui.painter().text(
                                                egui::pos2(adv_r.right() - 4.0, adv_r.center().y),
                                                Align2::RIGHT_CENTER,
                                                if self.ai.advanced_settings_open {
                                                    crate::i18n::pick("收起", "Hide")
                                                } else {
                                                    crate::i18n::pick("一般无需修改", "Optional")
                                                },
                                                FontId::proportional(11.0),
                                                pal.text_muted,
                                            );
                                            let mut just_opened_adv = false;
                                            if adv_resp.clicked() {
                                                self.ai.advanced_settings_open =
                                                    !self.ai.advanced_settings_open;
                                                just_opened_adv = self.ai.advanced_settings_open;
                                            }
                                            if self.ai.advanced_settings_open {
                                                let adv_box = egui::Frame::NONE
                                                    .fill(pal.surface_subtle())
                                                    .stroke(Stroke::new(
                                                        1.0_f32,
                                                        pal.chrome_separator(),
                                                    ))
                                                    .corner_radius(6.0)
                                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                                    .show(ui, |ui| {
                                                        ui.set_width(
                                                            (ui.available_width() - 2.0).max(60.0),
                                                        );
                                                        ui.spacing_mut().item_spacing.y = 4.0;
                                                        ui.checkbox(
                                                            &mut self.ai.draft_cfg.native_tools,
                                                            crate::i18n::pick(
                                                                "启用原生工具调用",
                                                                "Enable native tool calling",
                                                            ),
                                                        )
                                                        .on_hover_text(crate::i18n::pick(
                                                            "默认开启，让 AI 直接调用表格读写工具；仅当旧接口不支持工具参数报错时再关闭。",
                                                            "Enabled by default so AI invokes spreadsheet tools directly; disable only if a legacy endpoint rejects tool parameters.",
                                                        ));
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(
                                                                    crate::i18n::pick(
                                                                        "仅在提示接口不支持工具调用时关闭，改用纯文本指令方式。",
                                                                        "Disable only when the endpoint reports tool calls are unsupported, falling back to plain-text instructions.",
                                                                    ),
                                                                )
                                                                .size(11.0)
                                                                .color(pal.text_weak),
                                                            )
                                                            .wrap(),
                                                        );
                                                        ui.checkbox(
                                                            &mut self
                                                                .ai
                                                                .draft_cfg
                                                                .allow_unframed_text,
                                                            crate::i18n::pick(
                                                                "兼容旧版流式网关（放宽分段结束校验）",
                                                                "Legacy streaming gateway compatibility (relax stream-end framing)",
                                                            ),
                                                        )
                                                        .on_hover_text(crate::i18n::pick(
                                                            "仅当旧版代理网关缺少流式结束空行导致回复一直等待时开启。",
                                                            "Enable only when a legacy proxy gateway omits trailing stream newlines and causes responses to hang.",
                                                        ));
                                                        ui.add(
                                                            egui::Label::new(
                                                                egui::RichText::new(
                                                                    crate::i18n::pick(
                                                                        "若使用老旧内网中转代理时回复长期卡在生成中，可开启此兼容选项。",
                                                                        "Enable this compatibility option if replies stay stuck generating behind an older internal proxy.",
                                                                    ),
                                                                )
                                                                .size(11.0)
                                                                .color(pal.text_weak),
                                                            )
                                                            .wrap(),
                                                        );
                                                    });
                                                if just_opened_adv {
                                                    adv_box.response.scroll_to_me(Some(egui::Align::BOTTOM));
                                                }
                                            }
                                        });
                                    ui.add_space(4.0);
                                    let (fdiv, _) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), 1.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().rect_filled(fdiv, 0.0, pal.chrome_separator());
                                    ui.add_space(4.0);
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        if ui_kit::primary_button(
                                            ui,
                                            crate::i18n::pick("保存设置", "Save Settings"),
                                        )
                                        .clicked()
                                        {
                                            let next = self.ai.draft_cfg.clone();
                                            match next.endpoint() {
                                                Err(error) => {
                                                    self.ai.settings_error = Some(error.clone());
                                                    self.ai.status_hint = error;
                                                }
                                                Ok(_) => {
                                                    self.ai.settings_error = None;
                                                    let runtime_changed = self
                                                        .ai
                                                        .cfg
                                                        .base_url
                                                        .trim()
                                                        != next.base_url.trim()
                                                        || self.ai.cfg.code_backend
                                                            != next.code_backend
                                                        || self
                                                            .ai
                                                            .cfg
                                                            .python_exe_path
                                                            .trim()
                                                            != next.python_exe_path.trim()
                                                        || self.ai.cfg.fallback_to_monty
                                                            != next.fallback_to_monty
                                                        || self.ai.cfg.enable_rollout
                                                            != next.enable_rollout
                                                        || self.ai.cfg.mcp_servers
                                                            != next.mcp_servers;
                                                    if runtime_changed {
                                                        self.reset_ai_runtime_session();
                                                    }
                                                    if self
                                                        .ai
                                                        .os_python_probe
                                                        .cached_path
                                                        .as_deref()
                                                        != Some(next.python_exe_path.trim())
                                                    {
                                                        self.ai.detected_os_python = None;
                                                        self.ai.os_python_probe.cached_path = None;
                                                    }
                                                    self.ai.update_retry_tool_protocol(&next);
                                                    let mode_to_persist = if next.execution_mode
                                                        == AiExecutionMode::Turbo
                                                    {
                                                        self.ai.persisted_exec_mode
                                                    } else if self.ai.draft_mode_explicitly_set {
                                                        next.execution_mode.persisted_mode()
                                                    } else {
                                                        self.ai.persisted_exec_mode
                                                    };
                                                    self.update_runtime_approval_policy(next.execution_mode);
                                                    self.ai.cfg = next;
                                                    match self
                                                        .ai
                                                        .cfg
                                                        .try_save_with_persisted_mode(
                                                            mode_to_persist,
                                                        )
                                                    {
                                                        Ok(()) => {
                                                            self.ai.persisted_exec_mode = mode_to_persist;
                                                        self.ai.draft_mode_explicitly_set = false;
                                                        self.ai.settings_open = false;
                                                            self.ai.show_key = false;
                                                            self.ai.status_hint =
                                                                "模型配置已保存".into();
                                                        }
                                                        Err(e) => {
                                                            let msg = format!(
                                                                "模型配置已生效，但写入磁盘失败：{e}"
                                                            );
                                                            self.ai.settings_error =
                                                                Some(msg.clone());
                                                            self.ai.status_hint = msg;
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                        if ui_kit::secondary_button(
                                            ui,
                                            crate::i18n::pick("恢复默认", "Reset Defaults"),
                                        )
                                        .on_hover_text(crate::i18n::pick(
                                            "将当前表单重置为默认配置草稿，点击「保存设置」后生效",
                                            "Reset form to default draft; click Save Settings to apply",
                                        ))
                                        .clicked()
                                        {
                                            self.ai.draft_cfg = AiConfig::default();
                                            self.ai.draft_mode_explicitly_set = true;
                                            self.ai.show_key = false;
                                            self.ai.settings_error = None;
                                            self.ai.status_hint =
                                                "已恢复默认草稿，点击「保存设置」后生效".into();
                                        }
                                    });
                                });
                        });
                }

                // 2b. 操作确认卡片（区分红色高风险与琥珀常规确认；固定顶栏 + 限高滚动预览 + 固定底部按钮）
                if self.ai_session_matches_active_doc()
                    && let Some(label) = self.ai.confirmation_label.clone()
                {
                    let is_python_confirm = self.ai.pending_python.is_some();
                    let is_mcp_confirm = self
                        .ai
                        .pending_approval
                        .as_ref()
                        .is_some_and(|r| r.tool_name.starts_with("mcp__"));
                    let is_high_risk = self.pending_confirmation_is_high_risk();
                    let (card_bg, card_border, accent_fg, badge_bg, badge_fg, risk_badge) =
                        if is_high_risk {
                            (
                                pal.err_bg,
                                pal.err_border(),
                                pal.err_fg,
                                pal.err_fg,
                                pal.on_err(),
                                crate::i18n::pick("高风险", "High Risk"),
                            )
                        } else {
                            (
                                pal.warn_bg,
                                pal.warn_border(),
                                pal.warn_fg,
                                pal.card_bg,
                                pal.warn_fg,
                                crate::i18n::pick("需确认", "Confirm"),
                            )
                        };
                    let short_review = is_python_confirm && body_ui.available_height() < 180.0;
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 10,
                            right: 10,
                            top: if short_review { 0 } else { 8 },
                            bottom: if short_review { 0 } else { 2 },
                        })
                        .show(&mut body_ui, |ui| {
                            let banner = egui::Frame::NONE
                                .fill(card_bg)
                                .stroke(Stroke::new(1.0_f32, card_border))
                                .shadow(ui_kit::card_shadow(pal, 6, 2))
                                .inner_margin(egui::Margin {
                                    left: 13,
                                    right: 10,
                                    top: if short_review { 1 } else { 10 },
                                    bottom: if short_review { 1 } else { 10 },
                                })
                                .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                                .show(ui, |ui| {
                                    ui.set_width((ui.available_width() - 2.0).max(80.0));
                                    ui.spacing_mut().item_spacing.y = if short_review { 2.0 } else { 6.0 };

                                    // 固定顶栏：语义图标 + 标题 + 风险级别胶囊
                                    let (tr, _) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), 20.0),
                                        Sense::hover(),
                                    );
                                    let hdr_icon = if is_python_confirm {
                                        Icon::Code
                                    } else if is_mcp_confirm || is_high_risk {
                                        Icon::InvalidCircle
                                    } else {
                                        Icon::ErrorCheck
                                    };
                                    let ir = Rect::from_center_size(
                                        egui::pos2(tr.left() + 7.0, tr.center().y),
                                        Vec2::splat(13.0),
                                    );
                                    ui_icons::draw(ui.painter(), ir, hdr_icon, accent_fg);
                                    let title_txt = if is_python_confirm {
                                        crate::i18n::pick("确认执行 Python 脚本", "Confirm Python Script")
                                    } else if is_mcp_confirm {
                                        crate::i18n::pick(
                                            "确认调用外部 MCP 工具",
                                            "Confirm External MCP Tool",
                                        )
                                    } else {
                                        crate::i18n::pick("确认修改工作表", "Confirm Sheet Changes")
                                    };
                                    ui_kit::paint_medium(
                                        ui.painter(),
                                        egui::pos2(tr.left() + 18.0, tr.center().y),
                                        Align2::LEFT_CENTER,
                                        title_txt,
                                        13.0,
                                        accent_fg,
                                    );
                                    let risk_override = self.ai.pending_approval.as_ref().map(|r| r.risk);
                                    let display_risk_badge = match risk_override {
                                        Some(crate::ai_runtime::protocol::RiskLevel::DestructiveOrExternal) => {
                                            crate::i18n::pick("高风险", "High Risk")
                                        }
                                        Some(crate::ai_runtime::protocol::RiskLevel::BulkOrStructural) => {
                                            crate::i18n::pick("批量/结构", "Bulk/Struct")
                                        }
                                        _ => risk_badge,
                                    };
                                    let badge_font = ui_kit::medium_in(ui.ctx(), 11.0);
                                    let bg_galley = ui.painter().layout_no_wrap(
                                        display_risk_badge.to_owned(),
                                        badge_font.clone(),
                                        badge_fg,
                                    );
                                    let badge_w = bg_galley.size().x + 12.0;
                                    let badge_r = Rect::from_min_size(
                                        egui::pos2(tr.right() - badge_w, tr.center().y - 9.0),
                                        Vec2::new(badge_w, 18.0),
                                    );
                                    ui.painter().rect(
                                        badge_r,
                                        9.0,
                                        badge_bg,
                                        Stroke::new(1.0_f32, card_border),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui.painter().text(
                                        badge_r.center(),
                                        Align2::CENTER_CENTER,
                                        display_risk_badge,
                                        badge_font,
                                        badge_fg,
                                    );

                                    let preview_cap_h =
                                        (body_rect.height() * 0.34).clamp(88.0, 220.0);
                                    let allow_quick_auto =
                                        self.pending_confirmation_allows_auto() && !is_high_risk;
                                    if is_python_confirm {
                                        // Leave one divider, two layout gaps and a row of actions.
                                        // On short screens there may be less than 100 pt below the header.
                                        let footer = 1.0 + 2.0 * ui.spacing().item_spacing.y
                                            + crate::tokens::dialog::ACTION_MIN[1];
                                        let limit = (ui.available_height() - footer).clamp(16.0, 440.0);
                                        let request = self.ai.pending_approval.as_ref().map(|r| (r.turn_id, r.approval_id));
                                        egui::ScrollArea::vertical()
                                            .id_salt(("ai_python_review", self.doc_uid, request))
                                            .auto_shrink([false, true])
                                            .min_scrolled_height(0.0)
                                            .max_height(limit)
                                            .show(ui, |ui| {
                                                let out = self.effective_ai_output_dir();
                                                self.ai.python_review(
                                                    ui, &label, out, self.wb.path.is_some(), accent_fg, is_high_risk,
                                                );
                                                if let Some(req) = self.ai.pending_approval.as_ref() {
                                                    approval_ui::deny_reason(ui, &mut self.ai.deny_reason_draft);
                                                    if let Some(choice) = approval_ui::session_button(ui, req) {
                                                        runtime_approval_decision = Some(choice);
                                                    }
                                                }
                                                if allow_quick_auto && approval_ui::auto_button(ui) {
                                                    next_exec_mode = Some((AiExecutionMode::Auto, false));
                                                }
                                            });
                                    } else if is_mcp_confirm {
                                        ui.add(
                                            egui::Label::new(
                                                egui::RichText::new(&label)
                                                    .size(12.0)
                                                    .color(pal.text),
                                            )
                                            .wrap(),
                                        );
                                        egui::Frame::NONE
                                            .fill(pal.err_bg)
                                            .stroke(Stroke::new(1.0_f32, pal.err_border()))
                                            .corner_radius(f32::from(
                                                crate::tokens::surface::PILL_R,
                                            ))
                                            .inner_margin(egui::Margin::symmetric(8, 6))
                                            .show(ui, |ui| {
                                                ui.set_width(
                                                    (ui.available_width() - 2.0).max(60.0),
                                                );
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(crate::i18n::pick(
                                                            "外部系统风险提示：外部 MCP 操作在 CELLAN 之外执行，产生的结果无法通过 CELLAN 撤销；请仔细核对以下 JSON 参数后再授权。",
                                                            "External MCP warning: actions executed by external MCP servers cannot be undone by CELLAN. Review the JSON arguments below carefully before approving.",
                                                        ))
                                                        .size(11.0)
                                                        .color(pal.err_fg),
                                                    )
                                                    .wrap(),
                                                );
                                            });
                                        if let Some((approval_id, args_json)) = self
                                            .ai
                                            .pending_approval
                                            .as_ref()
                                            .and_then(|r| {
                                                r.detail
                                                    .as_deref()
                                                    .filter(|d| !d.trim().is_empty())
                                                    .map(|d| (r.approval_id, d.to_owned()))
                                            })
                                        {
                                            let toggle_id =
                                                egui::Id::new(("ai_mcp_args_open", approval_id));
                                            let mut args_open = ui.ctx().data_mut(|d| {
                                                *d.get_temp_mut_or(toggle_id, true)
                                            });
                                            let line_count = args_json.lines().count().max(1);
                                            let (mhdr, mresp) = ui.allocate_exact_size(
                                                Vec2::new(ui.available_width(), 20.0),
                                                Sense::click(),
                                            );
                                            if mresp.hovered() {
                                                ui.painter().rect_filled(mhdr, 4.0, pal.hover);
                                                ui.ctx().set_cursor_icon(
                                                    egui::CursorIcon::PointingHand,
                                                );
                                            }
                                            if args_open {
                                                ui_kit::caret(
                                                    ui,
                                                    egui::pos2(mhdr.left() + 6.0, mhdr.center().y),
                                                    pal.text_weak,
                                                );
                                            } else {
                                                ui_kit::caret_right(
                                                    ui,
                                                    egui::pos2(mhdr.left() + 6.0, mhdr.center().y),
                                                    pal.text_weak,
                                                );
                                            }
                                            ui.painter().text(
                                                egui::pos2(mhdr.left() + 16.0, mhdr.center().y),
                                                Align2::LEFT_CENTER,
                                                if crate::i18n::is_en() {
                                                    format!(
                                                        "Arguments JSON ({line_count} lines) · {}",
                                                        if args_open { "Collapse" } else { "Expand" }
                                                    )
                                                } else {
                                                    format!(
                                                        "调用参数 JSON（{line_count} 行）· {}",
                                                        if args_open { "收起" } else { "展开审阅" }
                                                    )
                                                },
                                                FontId::proportional(12.0),
                                                pal.text,
                                            );
                                            if mresp.clicked() {
                                                args_open = !args_open;
                                                ui.ctx().data_mut(|d| {
                                                    d.insert_temp(toggle_id, args_open)
                                                });
                                            }
                                            if args_open {
                                                egui::Frame::NONE
                                                    .fill(pal.grid_bg)
                                                    .stroke(Stroke::new(1.0_f32, pal.card_border))
                                                    .corner_radius(6.0)
                                                    .inner_margin(egui::Margin::symmetric(8, 6))
                                                    .show(ui, |ui| {
                                                        ui.set_width(
                                                            (ui.available_width() - 2.0).max(60.0),
                                                        );
                                                        egui::ScrollArea::both()
                                                            .id_salt((
                                                                "ai_mcp_args_preview",
                                                                approval_id,
                                                            ))
                                                            .max_height(
                                                                preview_cap_h.clamp(120.0, 220.0),
                                                            )
                                                            .auto_shrink([false, false])
                                                            .show(ui, |ui| {
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(
                                                                            &args_json,
                                                                        )
                                                                        .font(FontId::monospace(
                                                                            12.0,
                                                                        ))
                                                                        .color(pal.text),
                                                                    )
                                                                    .selectable(true),
                                                                );
                                                            });
                                                    });
                                            }
                                        }
                                    } else {
                                        egui::ScrollArea::vertical()
                                            .id_salt("ai_tool_approval")
                                            .max_height(56.0)
                                            .auto_shrink([false, true])
                                            .show(ui, |ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(&label)
                                                            .size(12.0)
                                                            .color(pal.text),
                                                    )
                                                    .wrap(),
                                                );
                                                if let Some(detail) = self
                                                    .ai
                                                    .pending_approval
                                                    .as_ref()
                                                    .and_then(|r| r.detail.as_deref())
                                                    .filter(|d| !d.trim().is_empty())
                                                {
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(detail)
                                                                .size(11.0)
                                                                .color(pal.text_weak),
                                                        )
                                                        .wrap(),
                                                    );
                                                }
                                            });
                                    }

                                    if !is_python_confirm && self.ai.pending_preview.is_some() {
                                        self.ai.draw_approval_pages(ui);
                                        let diff = self.ai.pending_preview.as_ref().expect("active preview");
                                        let preview_hdr = if crate::i18n::is_en() {
                                            format!(
                                                "Preview details · {} sample(s){}",
                                                diff.cells.len(),
                                                if diff.cells.len() >= 512 {
                                                    " (sample limit reached)"
                                                } else {
                                                    ""
                                                }
                                            )
                                        } else {
                                            format!(
                                                "预览明细 · {} 条示例{}",
                                                diff.cells.len(),
                                                if diff.cells.len() >= 512 {
                                                    "（已达示例上限）"
                                                } else {
                                                    ""
                                                }
                                            )
                                        };
                                        ui.label(
                                            egui::RichText::new(preview_hdr)
                                                .size(11.0)
                                                .color(pal.text_weak),
                                        );
                                        egui::Frame::NONE
                                            .fill(pal.card_bg)
                                            .stroke(Stroke::new(1.0_f32, pal.card_border))
                                            .corner_radius(6.0)
                                            .inner_margin(egui::Margin::symmetric(6, 4))
                                            .show(ui, |ui| {
                                                ui.set_width((ui.available_width() - 2.0).max(60.0));
                                                egui::ScrollArea::both()
                                                    .id_salt(("ai_diff_table", self.ai.pending_preview_index))
                                                    .max_height(preview_cap_h)
                                                    .auto_shrink([false, true])
                                                    .show_rows(
                                                        ui,
                                                        20.0,
                                                        diff.cells.len() + 1,
                                                        |ui, rows| {
                                                            egui::Grid::new("ai_diff_rows")
                                                                .striped(true)
                                                                .spacing(Vec2::new(10.0, 2.0))
                                                                .show(ui, |ui| {
                                                                    for i in rows {
                                                                        if i == 0 {
                                                                            for h in [
                                                                                crate::i18n::pick("位置", "Location"),
                                                                                crate::i18n::pick("原值 / 公式", "Before / Formula"),
                                                                                crate::i18n::pick("新值 / 公式", "After / Formula"),
                                                                            ] {
                                                                                ui.label(
                                                                                    egui::RichText::new(h)
                                                                                        .size(11.0)
                                                                                        .strong()
                                                                                        .color(pal.text_weak),
                                                                                );
                                                                            }
                                                                        } else {
                                                                            let (r, c, old, new) =
                                                                                &diff.cells[i - 1];
                                                                            ui.label(
                                                                                egui::RichText::new(
                                                                                    if diff
                                                                                        .rects
                                                                                        .is_empty()
                                                                                    {
                                                                                        crate::i18n::pick("工作表", "Sheet")
                                                                                            .into()
                                                                                    } else {
                                                                                        cell_name(
                                                                                            *r, *c,
                                                                                        )
                                                                                    },
                                                                                )
                                                                                .size(12.0)
                                                                                .color(
                                                                                    pal.text_weak,
                                                                                ),
                                                                            );
                                                                            for value in [old, new]
                                                                            {
                                                                                let single = sanitize_diff_preview_cell(value, 48);
                                                                                let resp = ui.add(
                                                                                    egui::Label::new(
                                                                                        egui::RichText::new(&single)
                                                                                            .size(12.0)
                                                                                            .color(if value.is_empty() {
                                                                                                pal.text_muted
                                                                                            } else {
                                                                                                pal.text
                                                                                            }),
                                                                                    )
                                                                                    .extend(),
                                                                                );
                                                                                if !value.is_empty()
                                                                                {
                                                                                    resp.on_hover_text(value);
                                                                                }
                                                                            }
                                                                        }
                                                                        ui.end_row();
                                                                    }
                                                                });
                                                        },
                                                    );
                                            });
                                    }

                                    // 固定底部操作栏（1px 分隔线 + 操作按钮，大 diff 绝不顶出视口）
                                    let (cdiv, _) = ui.allocate_exact_size(
                                        Vec2::new(ui.available_width(), 1.0),
                                        Sense::hover(),
                                    );
                                    ui.painter().rect_filled(cdiv, 0.0, card_border);
                                    if let Some(req) = self.ai.pending_approval.as_ref() {
                                        if !is_python_confirm {
                                            approval_ui::deny_reason(ui, &mut self.ai.deny_reason_draft);
                                        }
                                        ui.horizontal_wrapped(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                            if ui_kit::primary_button(
                                                ui,
                                                crate::i18n::pick("允许本次", "Approve"),
                                            )
                                            .clicked()
                                            {
                                                runtime_approval_decision = Some(
                                                    crate::ai_runtime::protocol::ApprovalDecision::Approve,
                                                );
                                            }
                                            if !is_python_confirm
                                                && let Some(choice) = approval_ui::session_button(ui, req)
                                            {
                                                runtime_approval_decision = Some(choice);
                                            }
                                            if !is_python_confirm
                                                && self
                                                    .ai
                                                    .pending_preview
                                                    .as_ref()
                                                    .is_some_and(|p| !p.rects.is_empty())
                                                && ui_kit::secondary_button(
                                                    ui,
                                                    crate::i18n::pick("定位预览", "Preview"),
                                                )
                                                .on_hover_text(crate::i18n::pick(
                                                    "在表格中高亮并定位到即将修改的单元格区域",
                                                    "Highlight and jump to the target cell range",
                                                ))
                                                .clicked()
                                            {
                                                jump_preview = true;
                                            }
                                            if ui_kit::secondary_button(
                                                ui,
                                                crate::i18n::pick("拒绝", "Deny"),
                                            )
                                            .on_hover_text(crate::i18n::pick(
                                                "拒绝此步并把原因反馈给 AI，继续当前对话",
                                                "Deny this action with feedback so AI adjusts its plan",
                                            ))
                                            .clicked()
                                            {
                                                let trimmed = self.ai.deny_reason_draft.trim();
                                                let reason = if trimmed.is_empty() {
                                                    "用户拒绝了本次操作".to_owned()
                                                } else {
                                                    trimmed.to_owned()
                                                };
                                                runtime_approval_decision = Some(
                                                    crate::ai_runtime::protocol::ApprovalDecision::Deny {
                                                        reason,
                                                    },
                                                );
                                            }
                                        });
                                    } else {
                                        ui.horizontal(|ui| {
                                            ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                                            if ui_kit::primary_button(
                                                ui,
                                                crate::i18n::pick("执行此操作", "Run Action"),
                                            )
                                            .clicked()
                                            {
                                                tool_approval = Some(true);
                                            }
                                            if !is_python_confirm
                                                && self
                                                    .ai
                                                    .pending_preview
                                                    .as_ref()
                                                    .is_some_and(|p| !p.rects.is_empty())
                                                && ui_kit::secondary_button(
                                                    ui,
                                                    crate::i18n::pick("定位预览", "Preview"),
                                                )
                                                .on_hover_text(crate::i18n::pick(
                                                    "在表格中高亮并定位到即将修改的单元格区域",
                                                    "Highlight and jump to the target cell range",
                                                ))
                                                .clicked()
                                            {
                                                jump_preview = true;
                                            }
                                            if ui_kit::secondary_button(
                                                ui,
                                                crate::i18n::pick("取消", "Cancel"),
                                            )
                                            .clicked()
                                            {
                                                tool_approval = Some(false);
                                            }
                                        });
                                    }
                                    if !is_python_confirm && allow_quick_auto && approval_ui::auto_button(ui) {
                                        next_exec_mode = Some((AiExecutionMode::Auto, false));
                                    }
                                });
                            let r = banner.response.rect;
                            ui.painter().rect_filled(
                                Rect::from_min_max(
                                    egui::pos2(r.left() + 1.0, r.top() + 5.0),
                                    egui::pos2(r.left() + 4.0, r.bottom() - 5.0),
                                ),
                                1.5,
                                accent_fg,
                            );
                        });
                    // A bottom panel with no room can overlap the review. The
                    // draft is untouched and returns as soon as there is space.
                    if is_python_confirm && body_ui.available_height() < 110.0 {
                        return;
                    }
                }

                // 3. 底部悬浮输入卡片（白底轻阴影悬浮于微灰画布之上，与对话卡片形成统一层叠语言）
                let compact_composer = body_ui.available_height() < 245.0;
                let composer_resp = egui::TopBottomPanel::bottom("wps_ai_composer")
                    .resizable(false)
                    .show_separator_line(false)
                    .frame(
                        egui::Frame::NONE
                            .fill(Color32::TRANSPARENT)
                            .inner_margin(egui::Margin {
                                left: if compact_composer { 4 } else { 10 },
                                right: if compact_composer { 4 } else { 10 },
                                top: if compact_composer { 4 } else { 6 },
                                bottom: if compact_composer { 4 } else { 10 },
                            }),
                    )
                    .show_inside(&mut body_ui, |ui| {
                        // 3a. 仅在已附带文件/文件夹或显式自定义导出目录时显示简洁附件标签（空闲零视觉噪音）
                        let mut has_composer_header = false;
                        if !self.ai.sandbox_mounts.is_empty() || self.ai.sandbox_output_dir.is_some()
                        {
                            has_composer_header = true;
                            let mounts_len = self.ai.sandbox_mounts.len();
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                                for (mi, path) in self.ai.sandbox_mounts.iter().enumerate() {
                                    let meta = cached_mount_meta_for(
                                        ctx,
                                        &self.ai.sandbox_mount_meta,
                                        path,
                                        mounts_len,
                                    );
                                    let icon = attachment_icon_for_entry(path, meta.is_file);
                                    let name = folder_display_name(path);
                                    let kind_lbl = if meta.is_file {
                                        crate::i18n::pick("只读文件", "Read-only file")
                                    } else {
                                        crate::i18n::pick("只读文件夹", "Read-only folder")
                                    };
                                    let size_note = meta
                                        .byte_len
                                        .map(|b| {
                                            if crate::i18n::is_en() {
                                                format!(" ({})", format_byte_size_short(b as usize))
                                            } else {
                                                format!("（{}）", format_byte_size_short(b as usize))
                                            }
                                        })
                                        .unwrap_or_default();
                                    let missing_note = if meta.exists {
                                        ""
                                    } else {
                                        crate::i18n::pick(
                                            "\n提示：当前路径暂不可访问",
                                            "\nNote: this path is currently inaccessible",
                                        )
                                    };
                                    let tip = if crate::i18n::is_en() {
                                        format!(
                                            "{kind_lbl}{size_note}: {}\nOriginal files will not be modified; click × to remove{missing_note}",
                                            path.display()
                                        )
                                    } else {
                                        format!(
                                            "{kind_lbl}{size_note}：{}\n不会修改原文件，点击 × 移除{missing_note}",
                                            path.display()
                                        )
                                    };
                                    if ai_attachment_chip(
                                        ui,
                                        egui::Id::new(("ai_ro_chip", mi)),
                                        icon,
                                        &name,
                                        false,
                                        !self.ai.busy,
                                        &tip,
                                    ) {
                                        remove_ro_mount = Some(mi);
                                    }
                                }
                                if let Some(out_dir) = &self.ai.sandbox_output_dir {
                                    let name = folder_display_name(out_dir);
                                    let label = if crate::i18n::is_en() {
                                        format!("Export to {name}")
                                    } else {
                                        format!("导出至 {name}")
                                    };
                                    let tip = if crate::i18n::is_en() {
                                        format!(
                                            "Custom export folder: {}\nCreate new files only; never overwrite or delete existing files. Click × to restore default sibling export folder",
                                            out_dir.display()
                                        )
                                    } else {
                                        format!(
                                            "自定义导出目录：{}\n仅新建文件，严禁覆盖或删除已有文件；点击 × 恢复默认同级 CELLAN_导出",
                                            out_dir.display()
                                        )
                                    };
                                    if ai_attachment_chip(
                                        ui,
                                        egui::Id::new("ai_out_chip"),
                                        Icon::SaveAs,
                                        &label,
                                        true,
                                        !self.ai.busy,
                                        &tip,
                                    ) {
                                        clear_output_dir = true;
                                    }
                                }
                            });
                        }
                        if !compact_composer
                            && !self.ai.busy
                            && self.ai.confirmation_label.is_none()
                            && (self.ai.mount_hint_stats.image_count > 0
                                || self.ai.mount_hint_stats.table_count > 0
                                || self.ai.sandbox_output_dir.is_some())
                        {
                            let active_sheet_has_data = self.ai.sandbox_output_dir.is_some()
                                && !self.wb.sheet(self.sheet_idx).is_empty();
                            let quick_actions =
                                self.ai.sandbox_quick_actions(active_sheet_has_data);
                            if !quick_actions.is_empty() {
                                if has_composer_header {
                                    ui.add_space(4.0);
                                }
                                has_composer_header = true;
                                ui.horizontal_wrapped(|ui| {
                                    ui.spacing_mut().item_spacing = Vec2::new(5.0, 4.0);
                                    for (qi, action) in quick_actions.iter().enumerate() {
                                        if ai_quick_action_chip(
                                            ui,
                                            egui::Id::new(("ai_sandbox_quick_chip", qi)),
                                            action.icon,
                                            action.label,
                                            action.tip,
                                        )
                                        .clicked()
                                        {
                                            send_prompt = Some((
                                                action.display_prompt.to_string(),
                                                Some(action.prompt.to_string()),
                                            ));
                                        }
                                    }
                                });
                            }
                        }
                        if has_composer_header {
                            ui.add_space(5.0);
                        }
                        let ctx_lbl = format_ai_selection_chip(
                            &self.wb.sheet(self.sheet_idx).name,
                            self.sel_rect(),
                        );
                        let last_has_err = !self.ai.busy
                            && self
                                .ai
                                .messages
                                .last()
                                .is_some_and(|m| m.error.is_some());

                        let te_id = egui::Id::new("wps_ai_draft_input");
                        let had_focus = ui.ctx().memory(|m| m.has_focus(te_id));
                        let focus_t = ui_kit::anim_bool(
                            ui.ctx(),
                            egui::Id::new("ai_composer_focus_t"),
                            had_focus,
                            0.12,
                        );
                        // 深色主题下聚焦保持柔和提亮（card_bg -> hover），避免反向下陷至更暗的 grid_bg
                        let focus_target = if pal.theme.is_dark() {
                            ui_kit::lerp_color(pal.card_bg, pal.hover, 0.45)
                        } else {
                            pal.grid_bg
                        };
                        let box_bg = ui_kit::lerp_color(pal.card_bg, focus_target, focus_t);
                        let border_col = ui_kit::lerp_color(pal.card_border, pal.accent, focus_t);
                        let border_w = 1.0 + 0.5 * focus_t;

                        let mut composer_control_clicked = false;
                        let box_resp = egui::Frame::NONE
                            .fill(box_bg)
                            .stroke(Stroke::new(border_w, border_col))
                            .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                            .shadow(ui_kit::card_shadow(pal, 8, 2))
                            .inner_margin(egui::Margin {
                                left: if compact_composer { 4 } else { 12 },
                                right: if compact_composer { 4 } else { 10 },
                                top: if compact_composer { 4 } else { 10 },
                                bottom: if compact_composer { 4 } else { 8 },
                            })
                            .show(ui, |ui| {
                                let avail_w = ui.available_width();
                                ui.set_max_width(avail_w);
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, if compact_composer { 2.0 } else { 5.0 });

                                if (!self.ai.pending_images.is_empty()
                                    || self.ai.pending_image_load.is_some())
                                    && !compact_composer
                                {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.spacing_mut().item_spacing = Vec2::new(4.0, 4.0);
                                        for (img_idx, img) in self.ai.pending_images.iter().enumerate() {
                                            let lbl = if img.label.trim().is_empty() {
                                                format!("image_{}", img_idx + 1)
                                            } else {
                                                img.label.clone()
                                            };
                                            let chip_txt = format!("🖼 {lbl} ×");
                                            if ui_kit::compact_button(ui, &chip_txt).clicked() && !self.ai.busy {
                                                remove_vision_image = Some(img_idx);
                                            }
                                        }
                                        if let Some(load) = &self.ai.pending_image_load {
                                            let chip_txt = format!(
                                                "⏳ {} ×",
                                                if load.label.trim().is_empty() {
                                                    crate::i18n::pick("正在处理图片…", "Preparing…")
                                                } else {
                                                    load.label.as_str()
                                                }
                                            );
                                            if ui_kit::compact_button(ui, &chip_txt).clicked() {
                                                cancel_vision_image_load = true;
                                            }
                                        }
                                    });
                                }

                                let te_resp = egui::ScrollArea::vertical()
                                    .id_salt("ai_composer_scroll")
                                    .max_height(if compact_composer { 24.0 } else { 120.0 })
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        let width = ui.available_width();
                                        let text_color = pal.text;
                                        let color_key = text_color.to_array();
                                        let font_atlas_now =
                                            crate::grid_render_cache::FontAtlasId::current(ui.ctx());
                                        let sys_fonts_gen_now = crate::system_fonts::generation();
                                        let draft_cache = &mut self.ai.draft_galley_cache;
                                        let mut layouter = |ui: &egui::Ui, text: &str, wrap_width: f32| {
                                            let text_sig =
                                                crate::comments_panel::text_fingerprint_128(text);
                                            let w_bits = wrap_width.to_bits();
                                            let ppp_bits = ui.ctx().pixels_per_point().to_bits();
                                            if let Some(entry) = draft_cache.as_ref()
                                                && entry.text_sig == text_sig
                                                && entry.wrap_width_bits == w_bits
                                                && entry.color == color_key
                                                && entry.pixels_per_point_bits == ppp_bits
                                                && entry.font_atlas == font_atlas_now
                                                && entry.sys_fonts_gen == sys_fonts_gen_now
                                            {
                                                return Arc::clone(&entry.galley);
                                            }
                                            let job = egui::text::LayoutJob::simple(
                                                text.to_owned(),
                                                FontId::proportional(13.0),
                                                text_color,
                                                wrap_width,
                                            );
                                            let g = ui.fonts(|f| f.layout_job(job));
                                            *draft_cache = Some(CachedAiDraftGalley {
                                                text_sig,
                                                wrap_width_bits: w_bits,
                                                color: color_key,
                                                pixels_per_point_bits: ppp_bits,
                                                font_atlas: font_atlas_now.clone(),
                                                sys_fonts_gen: sys_fonts_gen_now,
                                                galley: Arc::clone(&g),
                                            });
                                            g
                                        };
                                        ui_kit::multiline_edit_with_id_layouter_output(
                                            ui, te_id, &mut self.ai.draft, &mut layouter, |te| te
                                                .frame(false)
                                                .margin(egui::Margin::ZERO)
                                                .font(FontId::proportional(13.0))
                                                .desired_rows(if compact_composer { 1 } else { 2 })
                                                .desired_width(width)
                                                .return_key(Some(egui::KeyboardShortcut::new(
                                                    egui::Modifiers::SHIFT,
                                                    Key::Enter,
                                                )))
                                                .hint_text(
                                                    egui::RichText::new(if self.ai.busy {
                                                        crate::i18n::pick(
                                                            "执行中可继续输入插话纠偏…（Enter 发送）",
                                                            "Type to steer mid-turn… (Enter to send)",
                                                        )
                                                    } else {
                                                        crate::i18n::pick(
                                                            "输入需求，可拖入文件或粘贴路径…（Enter 发送）",
                                                            "Ask AI, drop files, or paste a path… (Enter to send)",
                                                        )
                                                    })
                                                    .size(12.0)
                                                    .color(pal.text_muted),
                                                ),
                                        )
                                        .response
                                    })
                                    .inner;

                                // 盒内第 1 行：紧凑选区上下文芯片 + 状态提示（固定整行占位、按悬停延迟注册提示，
                                // 杜绝点选不同单元格时芯片宽度变化触发 egui `repaint_on_widget_change` 额外重绘）
                                if !compact_composer || !self.ai.status_hint.is_empty() {
                                    let (_, row_r) = ui.allocate_space(Vec2::new(avail_w, 20.0));
                                    let chip_max_w = (avail_w * 0.52).clamp(80.0, 176.0);
                                    let cg = layout_singleline_truncated(
                                        ui.painter(),
                                        &ctx_lbl,
                                        FontId::proportional(11.0),
                                        pal.text,
                                        (chip_max_w - 22.0).max(40.0),
                                    );
                                    let chip_w = (cg.size().x + 22.0).min(chip_max_w);
                                    let chip_r = Rect::from_min_size(
                                        row_r.min,
                                        Vec2::new(chip_w, 20.0),
                                    );
                                    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
                                    let chip_bg = if is_hc {
                                        pal.card_bg
                                    } else if pal.theme.is_dark() {
                                        pal.surface_subtle()
                                    } else {
                                        pal.accent_tint.gamma_multiply(0.55)
                                    };
                                    let chip_border = if is_hc || pal.theme.is_dark() {
                                        pal.card_border
                                    } else {
                                        pal.accent_border()
                                    };
                                    ui.painter().rect(
                                        chip_r,
                                        5.0,
                                        chip_bg,
                                        Stroke::new(1.0_f32, chip_border),
                                        egui::StrokeKind::Inside,
                                    );
                                    ui_icons::draw(
                                        ui.painter(),
                                        Rect::from_center_size(
                                            egui::pos2(chip_r.left() + 9.0, chip_r.center().y),
                                            Vec2::splat(11.0),
                                        ),
                                        Icon::Grid,
                                        pal.brand_ink(),
                                    );
                                    let cg_pos = Align2::LEFT_CENTER
                                        .anchor_size(
                                            egui::pos2(chip_r.left() + 18.0, chip_r.center().y),
                                            cg.size(),
                                        )
                                        .min;
                                    ui.painter().galley(cg_pos, cg, pal.text);
                                    if ui.rect_contains_pointer(chip_r) {
                                        let ctx_tip = if crate::i18n::is_en() {
                                            format!("Active selection context: {ctx_lbl}")
                                        } else {
                                            format!("当前选区上下文：{ctx_lbl}")
                                        };
                                        ui.interact(
                                            chip_r,
                                            egui::Id::new("ai_ctx_chip_hover"),
                                            Sense::hover(),
                                        )
                                        .on_hover_text(ctx_tip);
                                    }

                                    if !self.ai.status_hint.is_empty() {
                                        let rem_w = (row_r.right() - chip_r.right() - 8.0).max(24.0);
                                        let st_col = if last_has_err {
                                            pal.err_fg
                                        } else {
                                            pal.text_weak
                                        };
                                        let st_g = layout_singleline_truncated(
                                            ui.painter(),
                                            &self.ai.status_hint,
                                            FontId::proportional(11.0),
                                            st_col,
                                            rem_w,
                                        );
                                        let clipped = st_g.elided;
                                        let st_size = st_g.size();
                                        let st_pos = Align2::RIGHT_CENTER
                                            .anchor_size(
                                                egui::pos2(row_r.right() - 2.0, row_r.center().y),
                                                st_size,
                                            )
                                            .min;
                                        let st_r = Rect::from_min_size(st_pos, st_size);
                                        ui.painter().galley(st_pos, st_g, st_col);
                                        if clipped && ui.rect_contains_pointer(st_r) {
                                            ui.interact(
                                                st_r,
                                                egui::Id::new("ai_status_hint_hover"),
                                                Sense::hover(),
                                            )
                                            .on_hover_text(&self.ai.status_hint);
                                        }
                                    }
                                }

                                // 盒内第 2 行：左为 [+] 附件入口 + 执行模式切换（手动 / 自动 / 跳过确认），右为发送 / 停止按钮
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let plus_resp = ai_attach_plus_btn(
                                        ui,
                                        egui::Id::new("ai_attach_plus_btn"),
                                        self.ai.attach_menu_open,
                                        !self.ai.busy && self.ai.pending_mounts.is_none(),
                                        crate::i18n::pick(
                                            "添加只读文件/文件夹或自定义导出目录（也可直接拖入或粘贴路径）",
                                            "Attach read-only files/folders or set export directory (or drop/paste paths)",
                                        ),
                                    );
                                    attach_btn_rect = Some(plus_resp.rect);
                                    if plus_resp.clicked() && !self.ai.busy {
                                        self.ai.attach_menu_open = !self.ai.attach_menu_open;
                                        toggled_attach_this_frame = true;
                                        composer_control_clicked = true;
                                    }
                                    if let Some(picked) = ai_execution_mode_pill(
                                        ui,
                                        egui::Id::new("ai_composer_exec_mode"),
                                        self.ai.cfg.execution_mode,
                                        self.ai.persisted_exec_mode,
                                        62.0,
                                    ) {
                                        if picked == AiExecutionMode::Turbo {
                                            self.ai.pending_turbo_confirm =
                                                Some(PendingTurboConfirm::Composer);
                                        } else {
                                            self.ai.pending_turbo_confirm = None;
                                            next_exec_mode = Some((picked, true));
                                        }
                                        composer_control_clicked = true;
                                    }
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if self.ai.pending_mounts.is_some() && !self.ai.busy {
                                                if ai_send_stop_btn(ui, true, true).clicked() {
                                                    self.cancel_pending_mounts();
                                                    composer_control_clicked = true;
                                                }
                                            } else if self.ai.busy {
                                                if ai_send_stop_btn(ui, true, true).clicked() {
                                                    self.stop_ai_generation();
                                                    composer_control_clicked = true;
                                                }
                                                let has_draft = !self.ai.draft.trim().is_empty();
                                                if has_draft
                                                    && ui_kit::compact_primary_button(
                                                        ui,
                                                        crate::i18n::pick("插话", "Steer"),
                                                    )
                                                    .on_hover_text(crate::i18n::pick(
                                                        "向正在执行的任务插入纠偏指令，不中断当前步骤",
                                                        "Inject mid-turn steering without cancelling",
                                                    ))
                                                    .clicked()
                                                {
                                                    let msg = self.ai.draft.trim().to_string();
                                                    self.ai.draft.clear();
                                                    steer_prompt = Some(msg);
                                                    composer_control_clicked = true;
                                                }
                                            } else {
                                                let has_draft = !self.ai.draft.trim().is_empty();
                                                if ai_send_stop_btn(ui, false, has_draft).clicked()
                                                    && has_draft
                                                {
                                                    let msg = self.ai.draft.trim().to_string();
                                                    self.ai.draft.clear();
                                                    send_prompt = Some((msg, None));
                                                    composer_control_clicked = true;
                                                }
                                            }
                                        },
                                    );
                                });

                                te_resp
                            });

                        let te_resp = box_resp.inner;
                        if focus_t > 0.01 && pal.theme != crate::theme::AppTheme::HighContrast {
                            ui.painter().rect_stroke(
                                box_resp.response.rect.expand(1.5),
                                13.0,
                                Stroke::new(2.0_f32, pal.accent.gamma_multiply(0.18 * focus_t)),
                                egui::StrokeKind::Outside,
                            );
                        }
                        if self.ai.request_input_focus {
                            te_resp.request_focus();
                            self.ai.request_input_focus = false;
                        } else if ui.input(|i| i.pointer.primary_clicked())
                            && ui.rect_contains_pointer(box_resp.response.rect)
                            && !te_resp.has_focus()
                            && !composer_control_clicked
                        {
                            te_resp.request_focus();
                        }
                        if had_focus
                            // 以按下时的修饰键为准，Shift 可能在同一帧内已松开。
                            && ui.input(|i| i.events.iter().any(|e| matches!(
                                e, egui::Event::Key {
                                    key: Key::Enter, pressed: true, repeat: false, modifiers, ..
                                } if modifiers.is_none()
                            )))
                            && ui_kit::text_edit_enter_submitted(ui, &te_resp)
                        {
                            let msg = self.ai.draft.trim().to_string();
                            if !msg.is_empty() {
                                self.ai.draft.clear();
                                if self.ai.busy {
                                    steer_prompt = Some(msg);
                                } else {
                                    send_prompt = Some((msg, None));
                                }
                            }
                        }
                    });

                // 4. 开放式对话阅读流（严格裁切于输入区顶部细线之上，杜绝滚动内容越界侵入输入框）
                let composer_rect = composer_resp.response.rect;
                let avail_chat = body_ui.available_rect_before_wrap();
                let chat_bottom = composer_rect.top().min(avail_chat.bottom());
                let chat_rect = Rect::from_min_max(
                    avail_chat.min,
                    egui::pos2(avail_chat.right(), chat_bottom.max(avail_chat.top())),
                );
                if chat_rect.height() > 8.0 {
                    let mut chat_ui = body_ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(chat_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    chat_ui.style_mut().visuals.clip_rect_margin = 0.0;
                    chat_ui.set_clip_rect(chat_rect.intersect(body_ui.clip_rect()));
                    egui::ScrollArea::vertical()
                        .id_salt("wps_ai_msgs")
                        .max_height(chat_rect.height())
                        .auto_shrink([false, false])
                        .stick_to_bottom(self.ai.stick_bottom_active)
                        .show(&mut chat_ui, |ui| {
                            egui::Frame::NONE
                                .inner_margin(egui::Margin {
                                    left: 10,
                                    right: 10,
                                    top: 10,
                                    bottom: 8,
                                })
                                .show(ui, |ui| {
                                    let avail_msg_w = ui.available_width().max(80.0);
                                    ui.set_width(avail_msg_w);
                                    ui.spacing_mut().item_spacing.y = 10.0;

                                // 4a. 空白欢迎态：品牌概览卡片 + 4 张独立推荐任务卡片
                                if self.ai.messages.is_empty() && chat_rect.height() < 115.0 {
                                    if chat_rect.height() >= 38.0 {
                                        ui.label(egui::RichText::new(crate::i18n::pick(
                                            "选中数据后，可让 AI 分析或解释当前选区。",
                                            "Select data to ask AI about it.",
                                        )).color(pal.text_weak).size(12.0));
                                    }
                                } else if self.ai.messages.is_empty() {
                                    // 留白较大时适度下沉欢迎区与推荐卡，靠近底部输入栏、消除中段空洞
                                    if chat_rect.height() > 430.0 {
                                        let push = ((chat_rect.height() - 410.0) * 0.45).clamp(0.0, 96.0);
                                        ui.add_space(push);
                                    }
                                    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
                                    let brand_accent = if is_hc {
                                        pal.accent
                                    } else if pal.theme.is_dark() {
                                        ui_kit::BRAND_AQUA_LIGHT
                                    } else {
                                        ui_kit::lerp_color(ui_kit::BRAND_AQUA, ui_kit::BRAND_MINT, 0.45)
                                    };
                                    let badge_bg = if is_hc {
                                        pal.card_bg
                                    } else if pal.theme.is_dark() {
                                        ui_kit::lerp_color(pal.card_bg, brand_accent, 0.18)
                                    } else {
                                        ui_kit::lerp_color(pal.page_bg, brand_accent, 0.14)
                                    };
                                    let badge_bd = if is_hc {
                                        pal.accent
                                    } else {
                                        ui_kit::lerp_color(pal.card_border, brand_accent, 0.42)
                                    };
                                    ui.horizontal(|ui| {
                                        ui.spacing_mut().item_spacing.x = 8.0;
                                        let (br, _) = ui.allocate_exact_size(Vec2::splat(26.0), Sense::hover());
                                        ui.painter().rect(
                                            br,
                                            7.0,
                                            badge_bg,
                                            Stroke::new(1.0_f32, badge_bd),
                                            egui::StrokeKind::Inside,
                                        );
                                        ui_icons::draw_mono(
                                            ui.painter(),
                                            Rect::from_center_size(br.center(), Vec2::splat(15.0)),
                                            Icon::AiSparkle,
                                            brand_accent,
                                        );
                                        ui.label(
                                            egui::RichText::new(crate::i18n::pick(
                                                "今天想先做什么？",
                                                "What would you like to do?",
                                            ))
                                            .font(ui_kit::ui_bold_in(ui.ctx(), crate::tokens::text::H1))
                                            .color(pal.text),
                                        );
                                    });
                                    ui.add(egui::Label::new(
                                        egui::RichText::new(crate::i18n::pick(
                                            "可分析表格数据、编写公式与整理排版。选中单元格或拖入文件即可开始。",
                                            "Select cells or drop a file to analyze data, write formulas, or format your sheet.",
                                        )).size(12.0).color(pal.text_weak),
                                    ).wrap());

                                    let (kicker_r, _) = ui.allocate_exact_size(
                                        Vec2::new(avail_msg_w, 16.0),
                                        Sense::hover(),
                                    );
                                    ui_kit::paint_medium(
                                        ui.painter(),
                                        egui::pos2(kicker_r.left() + 2.0, kicker_r.center().y),
                                        Align2::LEFT_CENTER,
                                        crate::i18n::pick("快捷开始", "Quick Start"),
                                        12.0,
                                        pal.text_weak,
                                    );

                                    ui.scope(|ui| {
                                        ui.spacing_mut().item_spacing.y = 7.0;
                                        for (si, (icon, sample, desc, tile_bg, tile_border, tile_fg)) in [
                                            (
                                                Icon::Chart,
                                                crate::i18n::pick(
                                                    "总结当前工作表的数据结构与关键指标",
                                                    "Summarize this sheet's structure and key metrics",
                                                ),
                                                crate::i18n::pick(
                                                    "提炼字段分布、核心指标与异常数据概览",
                                                    "Extract column profiles, KPIs, and anomalies",
                                                ),
                                                pal.info_bg,
                                                pal.info_border(),
                                                pal.brand_ink(),
                                            ),
                                            (
                                                Icon::Fx,
                                                crate::i18n::pick(
                                                    "为当前选区编写公式并自动填充计算",
                                                    "Write formulas and auto-fill the selection",
                                                ),
                                                crate::i18n::pick(
                                                    "生成动态公式并自动填充至目标单元格区域",
                                                    "Generate live formulas across the target range",
                                                ),
                                                pal.accent_tint,
                                                pal.accent_border(),
                                                pal.accent,
                                            ),
                                            (
                                                Icon::Pivot,
                                                crate::i18n::pick(
                                                    "按当前表数据新建一张分类汇总表",
                                                    "Create a grouped summary sheet from this data",
                                                ),
                                                crate::i18n::pick(
                                                    "按维度分组聚合统计并生成整洁汇总报表",
                                                    "Aggregate by category into a clean report",
                                                ),
                                                pal.info_bg,
                                                pal.info_border(),
                                                pal.brand_ink(),
                                            ),
                                            (
                                                Icon::ErrorCheck,
                                                crate::i18n::pick(
                                                    "排查并修复当前工作表中的公式错误",
                                                    "Find and fix formula errors on this sheet",
                                                ),
                                                crate::i18n::pick(
                                                    "定位 #REF! / #DIV/0! / #VALUE! 并一键修复",
                                                    "Locate #REF!, #DIV/0!, #VALUE! and fix cleanly",
                                                ),
                                                pal.warn_bg,
                                                pal.warn_border(),
                                                pal.warn_fg,
                                            ),
                                        ]
                                        .into_iter()
                                        .enumerate()
                                        {
                                            if ai_welcome_prompt_card(
                                                ui,
                                                egui::Id::new(("ai_sample_card", si)),
                                                avail_msg_w,
                                                icon,
                                                sample,
                                                desc,
                                                tile_bg,
                                                tile_border,
                                                tile_fg,
                                                pal,
                                            )
                                            .clicked()
                                            {
                                                send_prompt = Some((sample.to_string(), None));
                                            }
                                        }
                                    });
                                }

                                // 4b. 卡片式对话消息流
                                let last_can_retry = self.can_retry_ai_round_ui();
                                let can_restore = self.ai_session_matches_active_doc();
                                let demo_undo_idx = (ai_demo_enabled()
                                    && self.undo.depth() == (0, 0))
                                .then(|| {
                                    self.ai
                                        .messages
                                        .iter()
                                        .rposition(|m| !m.undo_ids.is_empty())
                                })
                                .flatten();
                                let undo_rev = (self.doc_uid, self.undo.done_revision());
                                if self.ai.undo_check_rev != Some(undo_rev) {
                                    self.ai.undo_check_rev = Some(undo_rev);
                                    self.ai.undo_check_cache.clear();
                                }
                                let chat_text_selectable = ctx
                                    .pointer_latest_pos()
                                    .is_some_and(|p| chat_rect.contains(p))
                                    || egui::text_selection::LabelSelectionState::load(ctx)
                                        .has_selection();
                                let font_atlas_now =
                                    crate::grid_render_cache::FontAtlasId::current(ctx);
                                let sys_fonts_gen_now = crate::system_fonts::generation();
                                let ppp_bits = ctx.pixels_per_point().to_bits();
                                let msg_len = self.ai.messages.len();
                                if msg_len > 0 {
                                    self.ai.markdown_cache.begin_frame();
                                }
                                for idx in 0..msg_len {
                                    let is_last = idx + 1 == msg_len;
                                    let role = self.ai.messages[idx].role;
                                    match role {
                                        AiRole::User => {
                                            let content_fp =
                                                crate::comments_panel::text_fingerprint_128(
                                                    &self.ai.messages[idx].content,
                                                );
                                            let sig = {
                                                use std::hash::{Hash, Hasher};
                                                let mut h = std::hash::DefaultHasher::new();
                                                (
                                                    0u8,
                                                    pal.theme as u8,
                                                    pal.text.to_array(),
                                                    content_fp,
                                                    avail_msg_w.to_bits(),
                                                    ppp_bits,
                                                    sys_fonts_gen_now,
                                                )
                                                    .hash(&mut h);
                                                h.finish()
                                            };
                                            if (!is_last || !self.ai.busy)
                                                && let Some(&(cached_sig, cached_h)) =
                                                    self.ai.card_heights.get(&idx)
                                                && cached_sig == sig
                                            {
                                                let probe = Rect::from_min_size(
                                                    ui.cursor().min,
                                                    Vec2::new(avail_msg_w, cached_h),
                                                );
                                                if !ui.is_rect_visible(probe) {
                                                    ui.allocate_space(Vec2::new(
                                                        avail_msg_w,
                                                        cached_h,
                                                    ));
                                                    continue;
                                                }
                                            }
                                            let txt = self.ai.messages[idx].content.as_str();
                                            let user_bg = match pal.theme {
                                                crate::theme::AppTheme::Dark => pal.hover,
                                                crate::theme::AppTheme::HighContrast => pal.card_bg,
                                                _ => pal.accent_tint,
                                            };
                                            let user_stroke = Stroke::new(
                                                1.0_f32,
                                                if pal.theme == crate::theme::AppTheme::HighContrast
                                                {
                                                    pal.card_border
                                                } else {
                                                    pal.accent_border()
                                                },
                                            );
                                            let max_w = (avail_msg_w - 30.0)
                                                .min(avail_msg_w * 0.86)
                                                .max(120.0);
                                            let galley = if let Some((csig, catlas, cg)) =
                                                self.ai.user_galley_cache.get(&idx)
                                                && *csig == sig
                                                && *catlas == font_atlas_now
                                            {
                                                Arc::clone(cg)
                                            } else {
                                                let mut job = egui::text::LayoutJob::default();
                                                job.wrap.max_width = max_w;
                                                job.halign = egui::Align::LEFT;
                                                job.append(
                                                    txt,
                                                    0.0,
                                                    egui::TextFormat {
                                                        font_id: FontId::proportional(13.0),
                                                        color: pal.text,
                                                        line_height: Some(20.0),
                                                        ..Default::default()
                                                    },
                                                );
                                                let g = ui.fonts(|f| f.layout_job(job));
                                                if self.ai.user_galley_cache.len() >= 64 {
                                                    self.ai.user_galley_cache.clear();
                                                }
                                                self.ai.user_galley_cache.insert(
                                                    idx,
                                                    (sig, font_atlas_now.clone(), Arc::clone(&g)),
                                                );
                                                g
                                            };
                                            let measured_w = galley
                                                .size()
                                                .x
                                                .ceil()
                                                .min(max_w)
                                                .max(24.0);
                                            let row_resp = ui.with_layout(
                                                egui::Layout::right_to_left(egui::Align::TOP),
                                                |ui| {
                                                    ui.allocate_ui_with_layout(
                                                        Vec2::new(measured_w + 26.0, 0.0),
                                                        egui::Layout::top_down(egui::Align::LEFT),
                                                        |ui| {
                                                            egui::Frame::NONE
                                                                .fill(user_bg)
                                                                .stroke(user_stroke)
                                                                .corner_radius(egui::CornerRadius {
                                                                    nw: 12,
                                                                    ne: 4,
                                                                    sw: 12,
                                                                    se: 12,
                                                                })
                                                                .shadow(ui_kit::card_shadow(pal, 4, 1))
                                                                .inner_margin(
                                                                    egui::Margin::symmetric(12, 8),
                                                                )
                                                                .show(ui, |ui| {
                                                                    ui.set_max_width(measured_w);
                                                                    ui.add(
                                                                        egui::Label::new(galley)
                                                                            .selectable(chat_text_selectable),
                                                                    );
                                                                });
                                                        },
                                                    );
                                                },
                                            );
                                            self.ai
                                                .card_heights
                                                .insert(idx, (sig, row_resp.response.rect.height()));
                                        }
                                        AiRole::Assistant => {
                                            let (action_count, err_count) = {
                                                let logs = &self.ai.messages[idx].tool_logs;
                                                if logs.is_empty() {
                                                    (0usize, 0usize)
                                                } else {
                                                    let last = logs.last().map_or("", String::as_str);
                                                    if let Some((length, tail, actions, count)) =
                                                        self.ai.tool_err_count_cache.get(&idx)
                                                        && *length == logs.len()
                                                        && tail.as_ref() == last
                                                    {
                                                        (*actions, *count)
                                                    } else {
                                                        let mut actions = 0usize;
                                                        let mut count = 0usize;
                                                        for l in logs {
                                                            if is_steer_tool_log(l) {
                                                                continue;
                                                            }
                                                            actions += 1;
                                                            if classify_tool_log(l).1 {
                                                                count += 1;
                                                            }
                                                        }
                                                        self.ai
                                                            .tool_err_count_cache
                                                            .insert(idx, (logs.len(), last.into(), actions, count));
                                                        (actions, count)
                                                    }
                                                }
                                            };
                                            let msg = &self.ai.messages[idx];
                                            let compact_timeline = !(is_last && self.ai.busy)
                                                && msg.error.is_none()
                                                && !msg.content.is_empty()
                                                && err_count == 0
                                                && completed_action_timeline(msg);
                                            let open_id = egui::Id::new(("ai_tools_open", idx, compact_timeline));
                                            let default_tools_open = (self.ai.busy
                                                && is_last
                                                && self.ai.messages[idx].content.is_empty())
                                                || err_count > 0
                                                || (compact_timeline && msg.timeline.iter()
                                                    .any(|e| e.user_toggled && e.expanded));
                                            let tools_open = ui.ctx().data(|d| {
                                                d.get_temp::<bool>(open_id)
                                                    .unwrap_or(default_tools_open)
                                            });
                                            let err_details_id =
                                                egui::Id::new(("ai_err_details_open", idx));
                                            let err_details_open = ui.ctx().data(|d| {
                                                d.get_temp::<bool>(err_details_id).unwrap_or(false)
                                            });
                                            let can_retry = is_last && last_can_retry;
                                            let usteps = self.ai.messages[idx].undo_ids.len();
                                            let group_undoable = if usteps > 0
                                                && self.ai_session_matches_active_doc()
                                            {
                                                let ids = &self.ai.messages[idx].undo_ids;
                                                let ids_sig = (
                                                    ids.len(),
                                                    ids.first().copied().unwrap_or(0),
                                                    ids.last().copied().unwrap_or(0),
                                                );
                                                if let Some(&(cached_sig, cached_ok)) =
                                                    self.ai.undo_check_cache.get(&idx)
                                                    && cached_sig == ids_sig
                                                {
                                                    cached_ok
                                                } else {
                                                    #[cfg(test)]
                                                    {
                                                        self.ai.undo_check_evals =
                                                            self.ai.undo_check_evals.saturating_add(1);
                                                    }
                                                    let ok = self.undo.can_group_undo(ids);
                                                    self.ai
                                                        .undo_check_cache
                                                        .insert(idx, (ids_sig, ok));
                                                    ok
                                                }
                                            } else {
                                                false
                                            };
                                            let can_undo = usteps > 0
                                                && !self.ai.busy
                                                && (group_undoable
                                                    || demo_undo_idx == Some(idx));
                                            let has_prior_edits = usteps > 0 && !can_undo;
                                            let sig = {
                                                use std::hash::{Hash, Hasher};
                                                let msg = &self.ai.messages[idx];
                                                let mut h = std::hash::DefaultHasher::new();
                                                (
                                                    1u8,
                                                    pal.theme as u8,
                                                    msg.content.len(),
                                                    msg.reasoning.len(),
                                                    msg.reasoning_open,
                                                    tools_open,
                                                    err_details_open,
                                                    msg.tool_logs.len(),
                                                    msg.timeline.len(),
                                                    err_count,
                                                    msg.exported_files.len(),
                                                    msg.error.as_ref().map(String::len),
                                                )
                                                    .hash(&mut h);
                                                (action_count, is_last && self.ai.busy, compact_timeline)
                                                    .hash(&mut h);
                                                for entry in &msg.timeline {
                                                    entry.expanded.hash(&mut h);
                                                    match &entry.kind {
                                                        AiTimelineKind::Reasoning {
                                                            round,
                                                            text,
                                                            live,
                                                            ..
                                                        } => {
                                                            (0u8, *round, text.len(), *live)
                                                                .hash(&mut h);
                                                        }
                                                        AiTimelineKind::ToolCall {
                                                            status,
                                                            output_summary,
                                                            output_detail,
                                                            duration_ms,
                                                            live_progress,
                                                            ..
                                                        } => {
                                                            (
                                                                1u8,
                                                                *status,
                                                                output_summary.len(),
                                                                output_detail.len(),
                                                                *duration_ms,
                                                                live_progress
                                                                    .as_ref()
                                                                    .map(String::len),
                                                            )
                                                                .hash(&mut h);
                                                        }
                                                        AiTimelineKind::SkillLoaded {
                                                            skill_name,
                                                            duration_ms,
                                                            ..
                                                        } => {
                                                            (2u8, skill_name.len(), *duration_ms)
                                                                .hash(&mut h);
                                                        }
                                                        AiTimelineKind::Steer {
                                                            text,
                                                            attachments,
                                                            ..
                                                        } => {
                                                            (3u8, text.len(), attachments.len())
                                                                .hash(&mut h);
                                                        }
                                                        AiTimelineKind::ApprovalDenied {
                                                            tool_name,
                                                            reason,
                                                            ..
                                                        } => {
                                                            (4u8, tool_name.len(), reason.len())
                                                                .hash(&mut h);
                                                        }
                                                        AiTimelineKind::Compacted {
                                                            before_items,
                                                            after_items,
                                                            before_tokens,
                                                            after_tokens,
                                                            summary_preview,
                                                            ..
                                                        } => {
                                                            (
                                                                5u8,
                                                                *before_items,
                                                                *after_items,
                                                                *before_tokens,
                                                                *after_tokens,
                                                                summary_preview
                                                                    .as_ref()
                                                                    .map(String::len),
                                                            )
                                                                .hash(&mut h);
                                                        }
                                                        AiTimelineKind::AssistantNote {
                                                            text,
                                                            ..
                                                        } => {
                                                            (6u8, text.len()).hash(&mut h);
                                                        }
                                                    }
                                                }
                                                (
                                                    can_retry,
                                                    can_restore,
                                                    can_undo,
                                                    has_prior_edits,
                                                    avail_msg_w.to_bits(),
                                                )
                                                    .hash(&mut h);
                                                h.finish()
                                            };
                                            if (!is_last || !self.ai.busy)
                                                && let Some(&(cached_sig, cached_h)) =
                                                    self.ai.card_heights.get(&idx)
                                                && cached_sig == sig
                                            {
                                                let probe = Rect::from_min_size(
                                                    ui.cursor().min,
                                                    Vec2::new(avail_msg_w, cached_h),
                                                );
                                                if !ui.is_rect_visible(probe) {
                                                    ui.allocate_space(Vec2::new(
                                                        avail_msg_w,
                                                        cached_h,
                                                    ));
                                                    continue;
                                                }
                                            }
                                            let AiState {
                                                messages,
                                                card_heights,
                                                markdown_cache,
                                                busy,
                                                confirmation_label,
                                                status_hint,
                                                runtime_sandbox_running,
                                                ..
                                            } = &mut *self.ai;
                                            let msg = &messages[idx];
                                            let has_timeline = !msg.timeline.is_empty();
                                            let has_reason = !has_timeline && !msg.reasoning.is_empty();
                                            let reason_open = msg.reasoning_open;
                                            let ai_busy = *busy;
                                            let has_confirm = confirmation_label.is_some();
                                            let sandbox_running = *runtime_sandbox_running;
                                            let live_status = status_hint.as_str();
                                            let mut toggle_reason = false;
                                            let mut toggled_timeline_idx: Option<usize> = None;

                                            // 助手回复卡片：纯白轻阴影独立卡片 + 紧凑头部（内嵌思考折叠胶囊）+ 嵌入式工具子卡片 + 底部动作条
                                            let inner_card_w = (avail_msg_w - 24.0).max(80.0);
                                            let turn_resp = egui::Frame::NONE
                                                .fill(pal.card_bg)
                                                .stroke(Stroke::new(1.0_f32, pal.card_border))
                                                .corner_radius(f32::from(crate::tokens::surface::CARD_R))
                                                .shadow(ui_kit::card_shadow(pal, 5, 1))
                                                .inner_margin(egui::Margin {
                                                    left: 11,
                                                    right: 11,
                                                    top: 7,
                                                    bottom: 7,
                                                })
                                                .show(ui, |ui| {
                                                    ui.set_width(inner_card_w);
                                                    ui.spacing_mut().item_spacing.y = 5.0;

                                                    // a) 紧凑卡片头：左侧 AI 身份微标，右侧按需内嵌「思考过程」折叠胶囊
                                                    ui.horizontal(|ui| {
                                                        ui.set_width(inner_card_w);
                                                        ui.spacing_mut().item_spacing.x = 5.0;
                                                        let (ai_ib, _) = ui.allocate_exact_size(
                                                            Vec2::splat(18.0),
                                                            Sense::hover(),
                                                        );
                                                        ui.painter().rect_filled(
                                                            ai_ib,
                                                            5.0,
                                                            pal.info_bg,
                                                        );
                                                        ui_icons::draw_excel(
                                                            ui.painter(),
                                                            ai_ib.shrink(3.0),
                                                            Icon::AiSparkle,
                                                            pal.brand_ink(),
                                                            true,
                                                        );
                                                        ui.label(
                                                            egui::RichText::new(crate::i18n::pick("AI 助手", "AI Assistant"))
                                                                .font(ui_kit::medium_in(
                                                                    ui.ctx(),
                                                                    12.0,
                                                                ))
                                                                .color(pal.text_weak),
                                                        );
                                                        if has_reason {
                                                            ui.with_layout(
                                                                egui::Layout::right_to_left(
                                                                    egui::Align::Center,
                                                                ),
                                                                |ui| {
                                                                    let r_lbl = if reason_open {
                                                                        crate::i18n::pick("思考过程 · 收起", "Reasoning · Hide")
                                                                    } else {
                                                                        crate::i18n::pick("已深度思考 · 展开", "Reasoning · Show")
                                                                    };
                                                                    let r_font =
                                                                        FontId::proportional(11.0);
                                                                    let rg = ui
                                                                        .painter()
                                                                        .layout_no_wrap(
                                                                            r_lbl.to_owned(),
                                                                            r_font.clone(),
                                                                            Color32::PLACEHOLDER,
                                                                        );
                                                                    let pill_w =
                                                                        (rg.size().x + 22.0)
                                                                            .min(inner_card_w - 76.0)
                                                                            .max(64.0);
                                                                    let (hdr, hresp) = ui
                                                                        .allocate_exact_size(
                                                                            Vec2::new(pill_w, 19.0),
                                                                            Sense::click(),
                                                                        );
                                                                    let hover_t = ui_kit::anim_bool(
                                                                        ui.ctx(),
                                                                        egui::Id::new((
                                                                            "ai_reason_hdr",
                                                                            idx,
                                                                        )),
                                                                        hresp.hovered(),
                                                                        0.11,
                                                                    );
                                                                    let pill_bg = ui_kit::lerp_color(
                                                                        pal.surface_subtle(),
                                                                        pal.hover,
                                                                        hover_t,
                                                                    );
                                                                    ui.painter().rect(
                                                                        hdr,
                                                                        5.0,
                                                                        pill_bg,
                                                                        Stroke::new(
                                                                            1.0_f32,
                                                                            ui_kit::lerp_color(
                                                                                pal.chrome_separator(),
                                                                                pal.card_border,
                                                                                hover_t,
                                                                            ),
                                                                        ),
                                                                        egui::StrokeKind::Inside,
                                                                    );
                                                                    let hdr_fg = ui_kit::lerp_color(
                                                                        pal.text_weak,
                                                                        pal.text,
                                                                        hover_t,
                                                                    );
                                                                    if reason_open {
                                                                        ui_kit::caret(
                                                                            ui,
                                                                            egui::pos2(
                                                                                hdr.left() + 7.0,
                                                                                hdr.center().y,
                                                                            ),
                                                                            hdr_fg,
                                                                        );
                                                                    } else {
                                                                        ui_kit::caret_right(
                                                                            ui,
                                                                            egui::pos2(
                                                                                hdr.left() + 7.0,
                                                                                hdr.center().y,
                                                                            ),
                                                                            hdr_fg,
                                                                        );
                                                                    }
                                                                    ui.painter().text(
                                                                        egui::pos2(
                                                                            hdr.left() + 16.0,
                                                                            hdr.center().y,
                                                                        ),
                                                                        Align2::LEFT_CENTER,
                                                                        r_lbl,
                                                                        r_font,
                                                                        hdr_fg,
                                                                    );
                                                                    if hresp.hovered() {
                                                                        ui.ctx().set_cursor_icon(
                                                                            egui::CursorIcon::PointingHand,
                                                                        );
                                                                    }
                                                                    if hresp.clicked() {
                                                                        toggle_reason = true;
                                                                    }
                                                                },
                                                            );
                                                        }
                                                    });

                                                    if has_reason && reason_open {
                                                        let q_resp = egui::Frame::NONE
                                                            .fill(pal.surface_subtle())
                                                            .stroke(Stroke::new(
                                                                1.0_f32,
                                                                pal.chrome_separator(),
                                                            ))
                                                            .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                                                            .inner_margin(egui::Margin {
                                                                left: 11,
                                                                right: 8,
                                                                top: 6,
                                                                bottom: 6,
                                                            })
                                                            .show(ui, |ui| {
                                                                let rw = (inner_card_w - 22.0)
                                                                    .max(60.0);
                                                                ui.set_width(rw);
                                                                egui::ScrollArea::vertical()
                                                                    .id_salt((
                                                                        "ai_reason_scroll",
                                                                        idx,
                                                                    ))
                                                                    .max_height(140.0)
                                                                    .auto_shrink([false, true])
                                                                    .show(ui, |ui| {
                                                                        render_streaming_text_blocks(
                                                                            ui,
                                                                            msg.reasoning.as_str(),
                                                                            12.0,
                                                                            pal.text_weak,
                                                                        );
                                                                    });
                                                            });
                                                        let r = q_resp.response.rect;
                                                        ui.painter().rect_filled(
                                                            Rect::from_min_max(
                                                                egui::pos2(
                                                                    r.left() + 2.0,
                                                                    r.top() + 5.0,
                                                                ),
                                                                egui::pos2(
                                                                    r.left() + 4.5,
                                                                    r.bottom() - 5.0,
                                                                ),
                                                            ),
                                                            1.2,
                                                            pal.accent_border(),
                                                        );
                                                    }

                                                    // 简单的成功回合共享摘要行，展开后仍显示完整的按时间排序的记录。
                                                    if action_count > 0 && (!has_timeline || compact_timeline) {
                                                        let any_err = err_count > 0;
                                                        let tools_running = is_last
                                                            && ai_busy
                                                            && !has_confirm
                                                            && (msg.content.is_empty()
                                                                || sandbox_running);
                                                        let (box_fill, box_stroke) =
                                                            if tools_running {
                                                                (pal.info_bg, pal.accent_border())
                                                            } else if any_err {
                                                                (pal.err_bg, pal.err_border())
                                                            } else {
                                                                (
                                                                    pal.surface_subtle(),
                                                                    pal.chrome_separator(),
                                                                )
                                                            };
                                                        egui::Frame::NONE
                                                            .fill(box_fill)
                                                            .stroke(Stroke::new(1.0_f32, box_stroke))
                                                            .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                                                            .inner_margin(egui::Margin::symmetric(
                                                                8, 4,
                                                            ))
                                                            .show(ui, |ui| {
                                                                let sub_w = (inner_card_w - 18.0)
                                                                    .max(60.0);
                                                                ui.set_width(sub_w);
                                                                ui.spacing_mut().item_spacing.y =
                                                                    2.0;
                                                                let (th, tresp) = ui
                                                                    .allocate_exact_size(
                                                                        Vec2::new(sub_w, 20.0),
                                                                        Sense::click(),
                                                                    );
                                                                let hover_t = ui_kit::anim_bool(
                                                                    ui.ctx(),
                                                                    egui::Id::new((
                                                                        "ai_tools_hdr",
                                                                        idx,
                                                                    )),
                                                                    tresp.hovered(),
                                                                    0.11,
                                                                );
                                                                if hover_t > 0.01 {
                                                                    ui.painter().rect_filled(
                                                                        th,
                                                                        5.0,
                                                                        ui_kit::lerp_color(
                                                                            Color32::TRANSPARENT,
                                                                            pal.hover,
                                                                            hover_t,
                                                                        ),
                                                                    );
                                                                }
                                                                let dot_c = egui::pos2(
                                                                    th.left() + 8.0,
                                                                    th.center().y,
                                                                );
                                                                if tools_running {
                                                                    paint_tiny_spinner(
                                                                        ui.painter(),
                                                                        dot_c,
                                                                        pal.accent,
                                                                        anim_t,
                                                                    );
                                                                } else if any_err {
                                                                    ui_icons::draw(
                                                                        ui.painter(),
                                                                        Rect::from_center_size(
                                                                            dot_c,
                                                                            Vec2::splat(13.0),
                                                                        ),
                                                                        Icon::InvalidCircle,
                                                                        pal.err_fg,
                                                                    );
                                                                } else {
                                                                    paint_tiny_check(
                                                                        ui.painter(),
                                                                        dot_c,
                                                                        pal.accent,
                                                                    );
                                                                }
                                                                let hdr_lbl = if crate::i18n::is_en() {
                                                                    if tools_running {
                                                                        if any_err {
                                                                            format!(
                                                                                "Running sheet actions ({} done, {} failed)",
                                                                                action_count,
                                                                                err_count
                                                                            )
                                                                        } else {
                                                                            format!(
                                                                                "Running sheet actions ({} done)",
                                                                                action_count
                                                                            )
                                                                        }
                                                                    } else if any_err {
                                                                        format!(
                                                                            "Ran {} sheet actions ({} failed)",
                                                                            action_count,
                                                                            err_count
                                                                        )
                                                                    } else {
                                                                        format!(
                                                                            "Completed {} sheet actions",
                                                                            action_count
                                                                        )
                                                                    }
                                                                } else if tools_running {
                                                                    if any_err {
                                                                        format!(
                                                                            "正在执行表格操作（已完成 {} 项，{} 项失败）",
                                                                            action_count,
                                                                            err_count
                                                                        )
                                                                    } else {
                                                                        format!(
                                                                            "正在执行表格操作（已完成 {} 项）",
                                                                            action_count
                                                                        )
                                                                    }
                                                                } else if any_err {
                                                                    format!(
                                                                        "已执行 {} 项表格操作（{} 项失败）",
                                                                        action_count,
                                                                        err_count
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "已完成 {} 项表格操作",
                                                                        action_count
                                                                    )
                                                                };
                                                                let hdr_fg = if tools_running {
                                                                    pal.accent
                                                                } else if any_err {
                                                                    pal.err_fg
                                                                } else {
                                                                    ui_kit::lerp_color(
                                                                        pal.text_weak,
                                                                        pal.text,
                                                                        hover_t,
                                                                    )
                                                                };
                                                                let hdr_font = ui_kit::medium_in(
                                                                    ui.ctx(),
                                                                    12.0,
                                                                );
                                                                let hdr_g = layout_singleline_truncated(
                                                                    ui.painter(),
                                                                    &hdr_lbl,
                                                                    hdr_font,
                                                                    hdr_fg,
                                                                    (sub_w - 34.0).max(40.0),
                                                                );
                                                                let hdr_clipped = hdr_g.elided;
                                                                let hdr_pos = Align2::LEFT_CENTER
                                                                    .anchor_size(
                                                                        egui::pos2(
                                                                            th.left() + 19.0,
                                                                            th.center().y,
                                                                        ),
                                                                        hdr_g.size(),
                                                                    )
                                                                    .min;
                                                                ui.painter()
                                                                    .galley(hdr_pos, hdr_g, hdr_fg);
                                                                if tools_open {
                                                                    ui_kit::caret(
                                                                        ui,
                                                                        egui::pos2(
                                                                            th.right() - 8.0,
                                                                            th.center().y,
                                                                        ),
                                                                        hdr_fg,
                                                                    );
                                                                } else {
                                                                    ui_kit::caret_right(
                                                                        ui,
                                                                        egui::pos2(
                                                                            th.right() - 8.0,
                                                                            th.center().y,
                                                                        ),
                                                                        hdr_fg,
                                                                    );
                                                                }
                                                                if tresp.hovered() {
                                                                    ui.ctx().set_cursor_icon(
                                                                        egui::CursorIcon::PointingHand,
                                                                    );
                                                                }
                                                                if tresp.clicked() {
                                                                    ui.ctx().data_mut(|d| {
                                                                        d.insert_temp(
                                                                            open_id,
                                                                            !tools_open,
                                                                        );
                                                                    });
                                                                }
                                                                if hdr_clipped {
                                                                    tresp.on_hover_text(&hdr_lbl);
                                                                }

                                                                if tools_open && !has_timeline {
                                                                    let (tdiv, _) = ui
                                                                        .allocate_exact_size(
                                                                            Vec2::new(sub_w, 1.0),
                                                                            Sense::hover(),
                                                                        );
                                                                    ui.painter().rect_filled(
                                                                        tdiv,
                                                                        0.0,
                                                                        pal.chrome_separator(),
                                                                    );
                                                                    let render_steps =
                                                                        |ui: &mut egui::Ui| {
                                                                            ui.spacing_mut()
                                                                                .item_spacing
                                                                                .y = 1.0;
                                                                            let list_resp =
                                                                                ui.vertical(|ui| {
                                                                                    ui.set_width(
                                                                                        ui.available_width(),
                                                                                    );
                                                                                    for (ti, tl) in
                                                                                        msg.tool_logs
                                                                                            .iter()
                                                                                            .enumerate()
                                                                                            .filter(|(_, tl)| {
                                                                                                !is_steer_tool_log(tl)
                                                                                            })
                                                                                    {
                                                                                        draw_ai_tool_step(
                                                                                            ui,
                                                                                            egui::Id::new((
                                                                                                "ai_step",
                                                                                                idx,
                                                                                                ti,
                                                                                            )),
                                                                                            tl,
                                                                                        );
                                                                                    }
                                                                                });
                                                                            let lr = list_resp
                                                                                .response
                                                                                .rect;
                                                                            let rail_x =
                                                                                lr.left() + 7.0;
                                                                            ui.painter()
                                                                                .line_segment(
                                                                                    [
                                                                                        egui::pos2(
                                                                                            rail_x,
                                                                                            lr.top() + 3.0,
                                                                                        ),
                                                                                        egui::pos2(
                                                                                            rail_x,
                                                                                            lr.bottom() - 3.0,
                                                                                        ),
                                                                                    ],
                                                                                    Stroke::new(
                                                                                        1.5_f32,
                                                                                        pal.chrome_separator(),
                                                                                    ),
                                                                                );
                                                                        };
                                                                    if action_count > 7 {
                                                                        egui::ScrollArea::vertical()
                                                                            .id_salt((
                                                                                "ai_tools_scroll",
                                                                                idx,
                                                                            ))
                                                                            .max_height(176.0)
                                                                            .auto_shrink([
                                                                                false, true,
                                                                            ])
                                                                            .show(ui, |ui| {
                                                                                ui.set_width(
                                                                                    ui.available_width(),
                                                                                );
                                                                                render_steps(ui);
                                                                            });
                                                                    } else {
                                                                        render_steps(ui);
                                                                    }
                                                                }
                                                            });
                                                    }

                                                    if has_timeline && (!compact_timeline || tools_open) {
                                                        toggled_timeline_idx = draw_ai_timeline_list(
                                                            ui,
                                                            idx,
                                                            &msg.timeline,
                                                            inner_card_w,
                                                            pal,
                                                            anim_t,
                                                        );
                                                    }

                                                    if is_last && ai_busy {
                                                        let applied_steers = msg
                                                            .timeline
                                                            .iter()
                                                            .filter(|e| {
                                                                matches!(
                                                                    e.kind,
                                                                    AiTimelineKind::Steer { .. }
                                                                )
                                                            })
                                                            .count();
                                                        for pending_steer in msg
                                                            .tool_logs
                                                            .iter()
                                                            .filter_map(|l| steer_tool_log_text(l))
                                                            .skip(applied_steers)
                                                        {
                                                            draw_ai_steer_card(
                                                                ui,
                                                                inner_card_w,
                                                                pal,
                                                                crate::i18n::pick(
                                                                    "插话纠偏 · 等待生效",
                                                                    "Steer · Pending",
                                                                ),
                                                                pending_steer,
                                                                &[],
                                                            );
                                                        }
                                                    }

                                                    // c) 助手 Markdown 正文阅读流
                                                    if !msg.content.is_empty() {
                                                        markdown::render_markdown_cached_with_selection(
                                                            ui,
                                                            markdown_cache,
                                                            msg.content.as_str(),
                                                            13.0,
                                                            pal.text,
                                                            ("ai_md", idx),
                                                            pal,
                                                            chat_text_selectable,
                                                        );
                                                    }
                                                    if is_last && ai_busy && !has_confirm {
                                                        if msg.content.is_empty() || sandbox_running
                                                        {
                                                            let busy_text = if sandbox_running
                                                                && !live_status.is_empty()
                                                            {
                                                                live_status
                                                            } else {
                                                                crate::i18n::pick("正在推理与生成答复…", "Thinking and generating…")
                                                            };
                                                            egui::Frame::NONE
                                                                .fill(pal.surface_subtle())
                                                                .stroke(Stroke::new(
                                                                    1.0_f32,
                                                                    pal.chrome_separator(),
                                                                ))
                                                                .corner_radius(6.0)
                                                                .inner_margin(
                                                                    egui::Margin::symmetric(8, 5),
                                                                )
                                                                .show(ui, |ui| {
                                                                    ui.set_width(
                                                                        (inner_card_w - 18.0)
                                                                            .max(60.0),
                                                                    );
                                                                    ui.horizontal(|ui| {
                                                                        ui.spacing_mut()
                                                                            .item_spacing
                                                                            .x = 6.0;
                                                                        let (dr, _) = ui
                                                                            .allocate_exact_size(
                                                                                Vec2::new(
                                                                                    22.0, 18.0,
                                                                                ),
                                                                                Sense::hover(),
                                                                            );
                                                                        paint_streaming_dots(
                                                                            ui.painter(),
                                                                            dr,
                                                                            pal.accent,
                                                                            anim_t,
                                                                        );
                                                                        ui.add(
                                                                            egui::Label::new(
                                                                                egui::RichText::new(
                                                                                    busy_text,
                                                                                )
                                                                                .size(12.0)
                                                                                .color(
                                                                                    if sandbox_running
                                                                                    {
                                                                                        pal.text
                                                                                    } else {
                                                                                        pal.text_weak
                                                                                    },
                                                                                ),
                                                                            )
                                                                            .wrap(),
                                                                        );
                                                                    });
                                                                });
                                                        } else {
                                                            // 首个 token 到达后保持轻量流式指示，直至生成完成
                                                            ui.horizontal(|ui| {
                                                                ui.spacing_mut().item_spacing.x =
                                                                    5.0;
                                                                let (dr, _) = ui
                                                                    .allocate_exact_size(
                                                                        Vec2::new(22.0, 16.0),
                                                                        Sense::hover(),
                                                                    );
                                                                paint_streaming_dots(
                                                                    ui.painter(),
                                                                    dr,
                                                                    pal.accent,
                                                                    anim_t,
                                                                );
                                                                ui.label(
                                                                    egui::RichText::new(crate::i18n::pick(
                                                                        "AI 正在生成…",
                                                                        "Generating…",
                                                                    ))
                                                                    .size(11.0)
                                                                    .color(pal.text_weak),
                                                                );
                                                            });
                                                        }
                                                    }

                                                    // 失去原回合读取依据后只能取回界面文字。
                                                    // 不能替用户把新选区、草稿图片或附件发给旧请求。
                                                    let draft_source = if msg
                                                        .error
                                                        .is_some()
                                                        && is_last
                                                        && !ai_busy
                                                        && !can_retry && can_restore
                                                    {
                                                        messages[..idx]
                                                            .iter()
                                                            .rev()
                                                            .find(|m| {
                                                                m.role == AiRole::User
                                                                    && !m.content.trim().is_empty()
                                                            })
                                                            .map(|m| m.content.as_str())
                                                    } else {
                                                        None
                                                    };
                                                    let error_has_action = msg
                                                        .error
                                                        .is_some()
                                                        && (can_retry
                                                            || draft_source.is_some());
                                                    if let Some(err) = msg.error.as_deref() {
                                                        let (err_summary, err_details) =
                                                            split_ai_error(err);
                                                        let mut next_err_details_open =
                                                            err_details_open;
                                                        let eb = egui::Frame::NONE
                                                            .fill(pal.err_bg)
                                                            .stroke(Stroke::new(
                                                                1.0_f32,
                                                                pal.err_border(),
                                                            ))
                                                            .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                                                            .inner_margin(egui::Margin {
                                                                left: 12,
                                                                right: 9,
                                                                top: 7,
                                                                bottom: 7,
                                                            })
                                                            .show(ui, |ui| {
                                                                ui.set_width(
                                                                    (inner_card_w - 22.0).max(60.0),
                                                                );
                                                                ui.spacing_mut().item_spacing.y =
                                                                    5.0;
                                                                ui.add(
                                                                    egui::Label::new(
                                                                        egui::RichText::new(
                                                                            err_summary,
                                                                        )
                                                                        .size(12.0)
                                                                        .color(pal.err_fg),
                                                                    )
                                                                    .wrap(),
                                                                );
                                                                if let Some(details) = err_details {
                                                                    let det_lbl = if err_details_open
                                                                    {
                                                                        "收起技术详情"
                                                                    } else {
                                                                        "查看技术详情"
                                                                    };
                                                                    let (dr, dresp) = ui
                                                                        .allocate_exact_size(
                                                                            Vec2::new(
                                                                                ui.available_width(),
                                                                                19.0,
                                                                            ),
                                                                            Sense::click(),
                                                                        );
                                                                    if dresp.hovered() {
                                                                        ui.painter().rect_filled(
                                                                            dr,
                                                                            4.0,
                                                                            pal.hover
                                                                                .gamma_multiply(0.6),
                                                                        );
                                                                        ui.ctx().set_cursor_icon(
                                                                            egui::CursorIcon::PointingHand,
                                                                        );
                                                                    }
                                                                    if err_details_open {
                                                                        ui_kit::caret(
                                                                            ui,
                                                                            egui::pos2(
                                                                                dr.left() + 5.0,
                                                                                dr.center().y,
                                                                            ),
                                                                            pal.text_weak,
                                                                        );
                                                                    } else {
                                                                        ui_kit::caret_right(
                                                                            ui,
                                                                            egui::pos2(
                                                                                dr.left() + 5.0,
                                                                                dr.center().y,
                                                                            ),
                                                                            pal.text_weak,
                                                                        );
                                                                    }
                                                                    ui.painter().text(
                                                                        egui::pos2(
                                                                            dr.left() + 14.0,
                                                                            dr.center().y,
                                                                        ),
                                                                        Align2::LEFT_CENTER,
                                                                        det_lbl,
                                                                        FontId::proportional(11.0),
                                                                        pal.text_weak,
                                                                    );
                                                                    if dresp.clicked() {
                                                                        next_err_details_open =
                                                                            !err_details_open;
                                                                    }
                                                                    if err_details_open {
                                                                        egui::Frame::NONE
                                                                            .fill(pal.card_bg)
                                                                            .stroke(Stroke::new(
                                                                                1.0_f32,
                                                                                pal.card_border,
                                                                            ))
                                                                            .corner_radius(f32::from(crate::tokens::surface::CONTROL_R))
                                                                            .inner_margin(
                                                                                egui::Margin::symmetric(
                                                                                    7, 5,
                                                                                ),
                                                                            )
                                                                            .show(ui, |ui| {
                                                                                ui.set_width(
                                                                                    (ui.available_width()
                                                                                        - 2.0)
                                                                                        .max(48.0),
                                                                                );
                                                                                ui.add(
                                                                                    egui::Label::new(
                                                                                        egui::RichText::new(details)
                                                                                            .font(FontId::monospace(11.0))
                                                                                            .color(pal.text_weak),
                                                                                    )
                                                                                    .selectable(true)
                                                                                    .wrap(),
                                                                                );
                                                                            });
                                                                    }
                                                                }
                                                                if error_has_action {
                                                                    ui.horizontal(|ui| {
                                                                        let (label, tip) = if can_retry {
                                                                            (
                                                                                crate::i18n::pick("重试", "Retry"),
                                                                                crate::i18n::pick("从失败的模型回合继续，保留已执行的编辑", "Continue the failed turn and keep previous edits"),
                                                                            )
                                                                        } else {
                                                                            (
                                                                                crate::i18n::pick("带回草稿", "Add to Draft"),
                                                                                crate::i18n::pick("将上次提问附加到草稿，核对选区和附件后再发送", "Append the previous question to the draft. Check the selection and attachments before sending."),
                                                                            )
                                                                        };
                                                                        if ai_micro_action(
                                                                            ui,
                                                                            egui::Id::new(("ai_err_retry_act", idx)),
                                                                            Icon::Refresh,
                                                                            label,
                                                                            true,
                                                                            tip,
                                                                        ).clicked() {
                                                                            if can_retry {
                                                                                retry_requested = true;
                                                                            } else {
                                                                                restore_prompt = draft_source.map(str::to_owned);
                                                                            }
                                                                        }
                                                                    });
                                                                }
                                                            });
                                                        if next_err_details_open != err_details_open
                                                        {
                                                            ui.ctx().data_mut(|d| {
                                                                d.insert_temp(
                                                                    err_details_id,
                                                                    next_err_details_open,
                                                                );
                                                            });
                                                        }
                                                        let r = eb.response.rect;
                                                        ui.painter().rect_filled(
                                                            Rect::from_min_max(
                                                                egui::pos2(
                                                                    r.left() + 1.0,
                                                                    r.top() + 4.0,
                                                                ),
                                                                egui::pos2(
                                                                    r.left() + 4.0,
                                                                    r.bottom() - 4.0,
                                                                ),
                                                            ),
                                                            1.5,
                                                            pal.err_fg,
                                                        );
                                                    }

                                                    // d2) 导出文件快捷子卡片（支持一键打开文件或打开所在文件夹）
                                                    if !msg.exported_files.is_empty() {
                                                        let parent_lbl = msg.exported_files[0]
                                                            .host_path
                                                            .parent()
                                                            .map(folder_display_name)
                                                            .unwrap_or_else(|| "CELLAN_导出".into());
                                                        egui::Frame::NONE
                                                            .fill(pal.surface_subtle())
                                                            .stroke(Stroke::new(
                                                                1.0_f32,
                                                                pal.card_border,
                                                            ))
                                                            .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                                                            .inner_margin(egui::Margin::symmetric(
                                                                9, 6,
                                                            ))
                                                            .show(ui, |ui| {
                                                                ui.set_width(
                                                                    (inner_card_w - 20.0).max(60.0),
                                                                );
                                                            ui.spacing_mut().item_spacing.y = 4.0;
                                                            ui.horizontal(|ui| {
                                                                ui.spacing_mut().item_spacing.x = 5.0;
                                                                let (ir, _) = ui.allocate_exact_size(
                                                                    Vec2::splat(13.0),
                                                                    Sense::hover(),
                                                                );
                                                                ui_icons::draw(
                                                                    ui.painter(),
                                                                    ir,
                                                                    Icon::SaveAs,
                                                                    pal.brand_ink(),
                                                                );
                                                                ui.label(
                                                                    egui::RichText::new(format!(
                                                                        "已导出 {} 个文件",
                                                                        msg.exported_files.len()
                                                                    ))
                                                                    .size(12.0)
                                                                    .strong()
                                                                    .color(pal.text),
                                                                );
                                                                ui.label(
                                                                    egui::RichText::new(format!(
                                                                        "· {parent_lbl}"
                                                                    ))
                                                                    .size(11.0)
                                                                    .color(pal.text_weak),
                                                                );
                                                            });
                                                            for (fi, exp) in
                                                                msg.exported_files.iter().enumerate()
                                                            {
                                                                let can_open =
                                                                    is_openable_spreadsheet_file(
                                                                        &exp.host_path,
                                                                    );
                                                                ui.horizontal(|ui| {
                                                                    ui.spacing_mut().item_spacing.x =
                                                                        5.0;
                                                                    let btn_reserve = if can_open {
                                                                        106.0
                                                                    } else {
                                                                        64.0
                                                                    };
                                                                    let name_w =
                                                                        (ui.available_width()
                                                                            - btn_reserve
                                                                            - 18.0)
                                                                            .max(48.0);
                                                                    let (ir, _) = ui
                                                                        .allocate_exact_size(
                                                                            Vec2::splat(12.0),
                                                                            Sense::hover(),
                                                                        );
                                                                    ui_icons::draw(
                                                                        ui.painter(),
                                                                        ir,
                                                                        attachment_icon_for_entry(
                                                                            &exp.host_path,
                                                                            true,
                                                                        ),
                                                                        pal.text_weak,
                                                                    );
                                                                    let exp_g = layout_singleline_truncated(
                                                                        ui.painter(),
                                                                        &exp.display_name,
                                                                        FontId::proportional(12.0),
                                                                        pal.text,
                                                                        name_w,
                                                                    );
                                                                    ui.add(
                                                                        egui::Label::new(exp_g)
                                                                            .selectable(false),
                                                                    )
                                                                    .on_hover_text(format!(
                                                                        "{}\n大小：{}",
                                                                        exp.host_path.display(),
                                                                        format_byte_size_short(
                                                                            exp.bytes_written
                                                                        )
                                                                    ));
                                                                    ui.with_layout(
                                                                        egui::Layout::right_to_left(
                                                                            egui::Align::Center,
                                                                        ),
                                                                        |ui| {
                                                                            ui.spacing_mut()
                                                                                .item_spacing
                                                                                .x = 4.0;
                                                                            if ai_micro_action(
                                                                                ui,
                                                                                egui::Id::new((
                                                                                    "ai_exp_dir",
                                                                                    idx,
                                                                                    fi,
                                                                                )),
                                                                                Icon::Open,
                                                                                "文件夹",
                                                                                false,
                                                                                "在资源管理器中打开所在文件夹并选中该文件",
                                                                            )
                                                                            .clicked()
                                                                            {
                                                                                reveal_exported_file =
                                                                                    Some(
                                                                                        exp.host_path
                                                                                            .clone(),
                                                                                    );
                                                                            }
                                                                            if can_open
                                                                                && ai_micro_action(
                                                                                    ui,
                                                                                    egui::Id::new((
                                                                                        "ai_exp_open",
                                                                                        idx,
                                                                                        fi,
                                                                                    )),
                                                                                    Icon::Sheet,
                                                                                    "打开",
                                                                                    true,
                                                                                    "在新标签页中打开导出的表格文件",
                                                                                )
                                                                                .clicked()
                                                                            {
                                                                                open_exported_file =
                                                                                    Some(
                                                                                        exp.host_path
                                                                                            .clone(),
                                                                                    );
                                                                            }
                                                                        },
                                                                    );
                                                                });
                                                            }
                                                        });
                                                }

                                                // e) 卡片底部微操作条（细分隔线 + 复制 / 重试 / 撤销本轮表格编辑）
                                                let can_copy = !msg.content.is_empty()
                                                    && !(is_last && ai_busy);
                                                let show_footer_retry =
                                                    can_retry && !error_has_action;
                                                if can_copy
                                                    || show_footer_retry
                                                    || can_undo
                                                    || has_prior_edits
                                                {
                                                    let (fdiv, _) = ui.allocate_exact_size(
                                                        Vec2::new(inner_card_w, 1.0),
                                                        Sense::hover(),
                                                    );
                                                    ui.painter().rect_filled(
                                                        fdiv,
                                                        0.0,
                                                        pal.chrome_separator(),
                                                    );
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing =
                                                            Vec2::new(4.0, 4.0);
                                                        if can_copy {
                                                            let copy_id = egui::Id::new((
                                                                "ai_msg_copied_until",
                                                                idx,
                                                            ));
                                                            let now = ui.ctx().input(|i| i.time);
                                                            let copied = ui.ctx().data(|d| {
                                                                d.get_temp::<f64>(copy_id)
                                                                    .unwrap_or(0.0)
                                                                    > now
                                                            });
                                                            if copied && !crate::debug_flags::shot()
                                                            {
                                                                ui.ctx().request_repaint_after(
                                                                    std::time::Duration::from_millis(
                                                                        180,
                                                                    ),
                                                                );
                                                            }
                                                            if ai_micro_action(
                                                                ui,
                                                                egui::Id::new((
                                                                    "ai_copy_act",
                                                                    idx,
                                                                )),
                                                                Icon::Copy,
                                                                if copied {
                                                                    crate::i18n::pick("已复制", "Copied")
                                                                } else {
                                                                    crate::i18n::pick("复制", "Copy")
                                                                },
                                                                copied,
                                                                crate::i18n::pick("复制本条完整答复", "Copy full reply"),
                                                            )
                                                            .clicked()
                                                            {
                                                                ui.ctx().copy_text(
                                                                    msg.content.clone(),
                                                                );
                                                                ui.ctx().data_mut(|d| {
                                                                    d.insert_temp(
                                                                        copy_id,
                                                                        now + 1.5,
                                                                    );
                                                                });
                                                            }
                                                        }
                                                        if show_footer_retry
                                                            && ai_micro_action(
                                                                ui,
                                                                egui::Id::new((
                                                                    "ai_retry_act",
                                                                    idx,
                                                                )),
                                                                Icon::Refresh,
                                                                crate::i18n::pick("重试", "Retry"),
                                                                true,
                                                                crate::i18n::pick(
                                                                    "从失败的模型回合继续，保留已执行的编辑",
                                                                    "Retry from the failed turn while keeping completed edits",
                                                                ),
                                                            )
                                                            .clicked()
                                                        {
                                                            retry_requested = true;
                                                        }
                                                        if can_undo
                                                            && ai_micro_action(
                                                                ui,
                                                                egui::Id::new((
                                                                    "ai_undo_act",
                                                                    idx,
                                                                )),
                                                                Icon::Undo,
                                                                crate::i18n::pick("撤销本轮表格编辑", "Undo AI Edits"),
                                                                false,
                                                                crate::i18n::pick(
                                                                    "撤销本轮在历史中记录的编辑，保留后续独立修改",
                                                                    "Undo the sheet edits recorded in this turn",
                                                                ),
                                                            )
                                                            .clicked()
                                                        {
                                                            undo_requested_idx = Some(idx);
                                                        } else if has_prior_edits {
                                                            ui.label(
                                                                egui::RichText::new(crate::i18n::pick(
                                                                    "已修改表格（可用 Ctrl+Z 撤销）",
                                                                    "Sheet modified (Ctrl+Z to undo)",
                                                                ))
                                                                .size(11.0)
                                                                .color(pal.text_muted),
                                                            );
                                                        }
                                                    });
                                                }
                                            });
                                            card_heights.insert(
                                                idx,
                                                (sig, turn_resp.response.rect.height()),
                                            );
                                            if toggle_reason {
                                                messages[idx].reasoning_open = !reason_open;
                                                card_heights.remove(&idx);
                                            }
                                            if let Some(ti) = toggled_timeline_idx
                                                && let Some(entry) =
                                                    messages[idx].timeline.get_mut(ti)
                                            {
                                                entry.expanded = !entry.expanded;
                                                entry.user_toggled = true;
                                                card_heights.remove(&idx);
                                                ui.ctx().request_repaint();
                                            }
                                        }
                                    }
                                }
                                if msg_len > 0 {
                                    self.ai.markdown_cache.prune_stale();
                                }
                                if self.ai.scroll_bottom {
                                    ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
                                    self.ai.scroll_bottom = false;
                                }
                            });
                        });
                }

                // 拖放文件/文件夹悬停反馈：仅在存在拖入文件时读取实时光标（避免每帧 Win32 光标查询）
                let hovering_attach_on_ai = if !self.ai.busy
                    && ctx.input(|i| !i.raw.hovered_files.is_empty())
                {
                    let live_drop_pos = self.drop_pointer_pos(ctx);
                    ctx.input(|i| {
                        let has_dir = i
                            .raw
                            .hovered_files
                            .iter()
                            .any(|f| f.path.as_ref().is_some_and(|p| p.is_dir()));
                        let pointer_in_panel =
                            live_drop_pos.is_some_and(|p| panel_rect.contains(p));
                        has_dir || pointer_in_panel
                    })
                } else {
                    false
                };
                if hovering_attach_on_ai {
                    let overlay_rect = body_rect.shrink(6.0);
                    if overlay_rect.width() > 40.0 && overlay_rect.height() > 40.0 {
                        ui.painter().rect_filled(
                            overlay_rect,
                            10.0,
                            pal.accent_tint.gamma_multiply(0.55),
                        );
                        ui.painter().rect_stroke(
                            overlay_rect,
                            10.0,
                            Stroke::new(2.0_f32, pal.accent),
                            egui::StrokeKind::Inside,
                        );
                        let banner_w = (overlay_rect.width() - 24.0).clamp(160.0, 290.0);
                        let banner_h = 54.0;
                        let banner_rect = Rect::from_center_size(
                            egui::pos2(
                                overlay_rect.center().x,
                                (overlay_rect.top() + 56.0).min(overlay_rect.center().y),
                            ),
                            Vec2::new(banner_w, banner_h),
                        );
                        ui.painter().rect(
                            banner_rect,
                            10.0,
                            pal.card_bg,
                            Stroke::new(1.5_f32, pal.accent),
                            egui::StrokeKind::Inside,
                        );
                        let ir = Rect::from_center_size(
                            egui::pos2(banner_rect.left() + 22.0, banner_rect.center().y),
                            Vec2::splat(18.0),
                        );
                        ui_icons::draw(ui.painter(), ir, Icon::FolderPlus, pal.accent);
                        ui_kit::paint_medium(
                            ui.painter(),
                            egui::pos2(banner_rect.left() + 38.0, banner_rect.center().y - 8.0),
                            Align2::LEFT_CENTER,
                            "松手将文件或文件夹附带给 AI",
                            12.0,
                            pal.text,
                        );
                        ui.painter().text(
                            egui::pos2(banner_rect.left() + 38.0, banner_rect.center().y + 10.0),
                            Align2::LEFT_CENTER,
                            "仅只读访问，不会修改原文件",
                            FontId::proportional(11.0),
                            pal.text_weak,
                        );
                    }
                }
            });

        // 轻量 [+] 附件弹出菜单（悬浮于 + 按钮上方，不占用主输入栏空间）
        if self.ai.attach_menu_open
            && !self.ai.busy
            && let Some(anchor) = attach_btn_rect
        {
            let has_custom_out = self.ai.sandbox_output_dir.is_some();
            let menu_w = 216.0_f32;
            let row_count = if has_custom_out { 6 } else { 5 };
            let menu_h = 12.0 + (row_count as f32) * 28.0 + 9.0 + 20.0;
            let screen = ctx.screen_rect();
            let desired_x = anchor
                .left()
                .clamp(screen.left() + 8.0, (screen.right() - menu_w - 8.0).max(8.0));
            let desired_y = (anchor.top() - menu_h - 6.0)
                .clamp(screen.top() + 8.0, (screen.bottom() - menu_h - 8.0).max(8.0));
            let out_tip = match self.effective_ai_output_dir() {
                Some((dir, true)) => format!(
                    "当前自定义导出目录：{}\n（仅新建文件，不覆盖已有文件）",
                    dir.display()
                ),
                Some((dir, false)) => format!(
                    "当前默认导出目录：{}\n（首次导出时自动创建，仅新建不覆盖）",
                    dir.display()
                ),
                None => "设置导出新文件的目录（仅新建，不覆盖已有文件）".into(),
            };
            let area_resp = egui::Area::new(egui::Id::new("ai_attach_popup_menu"))
                .order(egui::Order::Foreground)
                .fixed_pos(egui::pos2(desired_x, desired_y))
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(pal.dialog_bg)
                        .stroke(Stroke::new(1.0_f32, pal.card_border))
                        .corner_radius(f32::from(crate::tokens::surface::DIALOG_R))
                        .shadow(ui_kit::popup_shadow(pal))
                        .inner_margin(egui::Margin::same(6))
                        .show(ui, |ui| {
                            ui.set_width(menu_w - 12.0);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            if ai_attach_menu_row(
                                ui,
                                egui::Id::new("ai_menu_pick_files"),
                                Icon::DocLink,
                                crate::i18n::pick("选择文件…", "Select Files…"),
                                crate::i18n::pick(
                                    "附带本地表格、图片或文本文件（只读，不修改原文件）",
                                    "Attach local spreadsheets, images, or text files (read-only)",
                                ),
                            )
                            .clicked()
                            {
                                pick_ro_files = true;
                                self.ai.attach_menu_open = false;
                            }
                            if ai_attach_menu_row(
                                ui,
                                egui::Id::new("ai_menu_pick_folder"),
                                Icon::FolderPlus,
                                crate::i18n::pick("选择文件夹…", "Select Folder…"),
                                crate::i18n::pick(
                                    "附带本地文件夹供 AI 只读扫描与批量处理",
                                    "Attach a local folder for read-only AI scanning and batch analysis",
                                ),
                            )
                            .clicked()
                            {
                                pick_ro_mount = true;
                                self.ai.attach_menu_open = false;
                            }
                            if ai_attach_menu_row(
                                ui,
                                egui::Id::new("ai_menu_paste_image"),
                                Icon::PastePic,
                                crate::i18n::pick("粘贴截图（多模态）", "Paste Screenshot (Vision)"),
                                crate::i18n::pick(
                                    "将剪贴板图片随本轮消息发给多模态 AI 模型分析",
                                    "Attach a clipboard screenshot to this turn for multimodal vision analysis",
                                ),
                            )
                            .clicked()
                            {
                                paste_vision_image = true;
                                self.ai.attach_menu_open = false;
                            }
                            if ai_attach_menu_row(
                                ui,
                                egui::Id::new("ai_menu_pick_image"),
                                Icon::Image,
                                crate::i18n::pick("附加图片（多模态）…", "Attach Image (Vision)…"),
                                crate::i18n::pick(
                                    "选择本地图片并随本轮消息发给多模态 AI 模型分析",
                                    "Attach a local image file to this turn for multimodal vision analysis",
                                ),
                            )
                            .clicked()
                            {
                                pick_vision_image = true;
                                self.ai.attach_menu_open = false;
                            }
                            let (sep_r, _) = ui.allocate_exact_size(
                                Vec2::new(ui.available_width(), 7.0),
                                Sense::hover(),
                            );
                            ui.painter().line_segment(
                                [
                                    egui::pos2(sep_r.left() + 4.0, sep_r.center().y),
                                    egui::pos2(sep_r.right() - 4.0, sep_r.center().y),
                                ],
                                Stroke::new(1.0_f32, pal.chrome_separator()),
                            );
                            if ai_attach_menu_row(
                                ui,
                                egui::Id::new("ai_menu_pick_out"),
                                Icon::SaveAs,
                                crate::i18n::pick("自定义导出目录…", "Custom Export Folder…"),
                                &out_tip,
                            )
                            .clicked()
                            {
                                pick_output_dir = true;
                                self.ai.attach_menu_open = false;
                            }
                            if has_custom_out
                                && ai_attach_menu_row(
                                    ui,
                                    egui::Id::new("ai_menu_reset_out"),
                                    Icon::Undo,
                                    crate::i18n::pick("恢复默认导出目录", "Reset Export Folder"),
                                    crate::i18n::pick(
                                        "恢复为工作簿同级 CELLAN_导出（首次导出自动创建）",
                                        "Reset to the default sibling CELLAN_导出 folder",
                                    ),
                                )
                                .clicked()
                            {
                                clear_output_dir = true;
                                self.ai.attach_menu_open = false;
                            }
                            ui.add_space(2.0);
                            ui.label(
                                egui::RichText::new(crate::i18n::pick(
                                    "也可直接拖入文件，或在输入框粘贴路径",
                                    "Or drag files directly or paste paths into the input",
                                ))
                                .size(11.0)
                                .color(pal.text_muted),
                            );
                        });
                });
            let popup_rect = area_resp.response.rect;
            let esc_or_outside = ctx.input(|i| {
                i.key_pressed(Key::Escape)
                    || (!toggled_attach_this_frame
                        && i.pointer.primary_pressed()
                        && i.pointer.interact_pos().is_some_and(|p| {
                            !popup_rect.contains(p) && !anchor.contains(p)
                        }))
            });
            if esc_or_outside {
                self.ai.attach_menu_open = false;
            }
        }

        if close_panel {
            self.ai.open = false;
            self.ai.attach_menu_open = false;
            self.ai.confirm_new_chat = false;
            self.ai.pending_turbo_confirm = None;
            self.ai.ai_panel_rect = None;
            self.ai.clear_render_caches();
        }
        if clear_chat {
            self.new_ai_chat();
        }
        if compact_requested {
            self.compact_ai_session();
        }
        if let Some(path) = resume_rollout_path
            && let Err(err) = self.start_resume_ai_rollout(path, ctx)
        {
            self.ai.status_hint = err;
        }
        if pick_ro_files && !self.ai.busy {
            if let Some(files) = crate::native_dialog::FileDialog::new()
                .set_title("选择要附带的只读文件")
                .pick_files()
            {
                self.queue_read_only_attachments(files);
            }
        }
        if pick_ro_mount && !self.ai.busy {
            if let Some(dir) = crate::native_dialog::FileDialog::new()
                .set_title("选择要附带的只读文件夹")
                .pick_folder()
            {
                self.queue_read_only_attachments(vec![dir]);
            }
        }
        if cancel_vision_image_load {
            self.ai.pending_image_load = None;
            self.ai.status_hint = crate::i18n::pick("已取消图片处理", "Image preparation cancelled").to_owned();
        }
        if let Some(idx) = remove_vision_image
            && !self.ai.busy
            && idx < self.ai.pending_images.len()
        {
            self.ai.pending_image_epoch = self.ai.pending_image_epoch.wrapping_add(1);
            self.ai.pending_images.remove(idx);
            if self.ai.pending_images.is_empty() {
                self.ai.pending_images_doc_uid = None;
            }
        }
        if paste_vision_image && !self.ai.busy {
            self.ai.start_vision_clipboard_load(self.doc_uid, Some(ctx.clone()));
        }
        if pick_vision_image && !self.ai.busy && !self.ai.vision_load_busy(self.doc_uid) {
            if self.ai.pending_images.len() >= crate::ai_runtime::protocol::MAX_IMAGES_PER_MESSAGE {
                self.ai.status_hint = crate::i18n::pick(
                    "单轮最多附加 8 张图片",
                    "At most 8 images can be attached per message",
                )
                .to_owned();
            } else if let Some(path) = crate::native_dialog::FileDialog::new()
                .set_title(crate::i18n::pick("附加多模态图片", "Attach Image for Vision AI"))
                .add_filter(
                    crate::i18n::pick("图片文件", "Images"),
                    crate::wps_data_tools::image_table::IMAGE_EXTENSIONS,
                )
                .pick_file()
            {
                self.ai.start_vision_image_file_load(self.doc_uid, path, Some(ctx.clone()));
            }
        }
        if let Some(idx) = remove_ro_mount
            && !self.ai.busy
        {
            self.ai.remove_sandbox_mount(idx);
        }
        if pick_output_dir && !self.ai.busy {
            if let Some(dir) = crate::native_dialog::FileDialog::new()
                .set_title("自定义导出目录（仅允许新建文件）")
                .pick_folder()
            {
                self.ai.set_sandbox_output_dir(self.doc_uid, Some(dir));
            }
        }
        if clear_output_dir && !self.ai.busy {
            self.ai.set_sandbox_output_dir(self.doc_uid, None);
        }
        if let Some(path) = open_exported_file {
            self.open_in_new_tab(path);
        }
        if let Some(path) = reveal_exported_file {
            reveal_file_in_explorer(&path);
        }
        if let Some(idx) = undo_requested_idx {
            self.undo_ai_message(idx);
        }
        if jump_preview && self.ai_session_matches_active_doc()
            && let Some(prev) = self.ai.pending_preview.as_ref()
            && let Some(&(r1, c1, r2, c2)) = prev.rects.first()
            && let Err(msg) = self.apply_goto_ranges(Some(prev.sheet_idx), &[((r1, c1), (r2, c2))])
        {
            self.status = msg;
        }
        if let Some((mode, persist)) = next_exec_mode {
            self.set_ai_execution_mode_with_persist(mode, persist, ctx);
        } else if let Some(decision) = runtime_approval_decision {
            self.resolve_ai_approval(decision, ctx);
        } else if let Some(approved) = tool_approval {
            self.answer_ai_confirmation(approved, ctx);
        }
        if let Some(prompt) = restore_prompt {
            if !self.ai.busy && self.ai_session_matches_active_doc() {
                if !self.ai.draft.is_empty() && !self.ai.draft.ends_with('\n') {
                    self.ai.draft.push('\n');
                }
                self.ai.draft.push_str(&prompt);
                self.ai.request_input_focus = true;
                self.ai.status_hint = crate::i18n::pick(
                    "提问已带回草稿，请核对当前工作表、选区和附件后发送。",
                    "Question added to the draft. Check the sheet, selection and attachments before sending.",
                ).to_owned();
            }
        } else if retry_requested {
            self.retry_failed_ai_round();
        } else if let Some(steer_msg) = steer_prompt {
            self.steer_ai_turn(steer_msg);
        } else if let Some((display, wire)) = send_prompt {
            self.start_ai_prompt_with_wire(display, wire);
        }
    }

    /// Invoke one of the 4 WPS-AI-style selection quick actions from Ribbon or cell context menu.
    pub(crate) fn invoke_ai_quick_action(&mut self, kind: crate::ai_quick_actions::AiQuickKind) {
        if !self.finish_pending_edit() {
            return;
        }
        let rects = self.sel_rects();
        let prompt = crate::ai_quick_actions::build_quick_prompt(
            kind,
            &self.wb,
            self.sheet_idx,
            self.sel,
            &rects,
        );
        self.ai.open = true;
        self.ai.settings_open = false;
        self.ai.attach_menu_open = false;
        if prompt.auto_submit {
            if self.ai.busy {
                self.ai.status_hint = crate::i18n::pick(
                    "AI 正在处理当前任务，请等待完成或先点击停止后再使用快捷操作",
                    "AI is busy with the current task; wait or stop it before running a quick action",
                )
                .to_owned();
            } else {
                self.start_ai_prompt_with_options(
                    prompt.display_text,
                    Some(prompt.wire_text),
                    false,
                );
            }
        } else {
            if !self.ai.draft.is_empty() && !self.ai.draft.ends_with('\n') {
                self.ai.draft.push('\n');
            }
            self.ai.draft.push_str(&prompt.wire_text);
            self.ai.request_input_focus = true;
        }
    }
}

fn completed_action_timeline(msg: &AiMessage) -> bool {
    let real_actions = msg
        .tool_logs
        .iter()
        .filter(|l| !is_steer_tool_log(l))
        .count();
    if real_actions < 2 {
        return false;
    }
    let mut successful_actions = 0;
    for entry in &msg.timeline {
        match &entry.kind {
            AiTimelineKind::Reasoning { live: false, .. } => {}
            AiTimelineKind::ToolCall { status: AiTimelineToolStatus::Ok, .. } => {
                successful_actions += 1;
            }
            // Always surface errors, ongoing work and interleaved notes or decisions.
            _ => return false,
        }
    }
    successful_actions == real_actions
}

fn classify_tool_log(log: &str) -> (Icon, bool) {
    let log = log.rsplit_once(" · 模型等待 ").map_or(log, |(step, _)| step);
    let is_err = ["失败", "未执行", "拒绝", "错误", "无效", "不支持", "为空", "核对发现差异", "核对有差异"]
        .iter()
        .any(|w| log.contains(w));
    if is_err {
        return (Icon::InvalidCircle, true);
    }
    let icon = if log.contains("Python") || log.contains("沙箱") {
        Icon::Code
    } else if log.contains("批注") {
        Icon::Comment
    } else if log.starts_with("读取") || log.starts_with("查看") {
        Icon::Sheet
    } else if log.starts_with("搜索") {
        Icon::Find
    } else if log.starts_with("试算") || log.starts_with("填充公式") {
        Icon::Fx
    } else if log.starts_with("写入") {
        Icon::PasteValues123
    } else if log.starts_with("设置样式") || log.starts_with("高亮") {
        Icon::Brush
    } else if log.starts_with("新建工作表") || log.starts_with("切换") || log.starts_with("重命名") {
        Icon::Sheet
    } else if log.contains("排序") {
        Icon::SortAsc
    } else if log.contains("重复") {
        Icon::RemoveDup
    } else if log.contains("合并") {
        Icon::Merge
    } else if log.contains("清除") || log.contains("清空") {
        Icon::Eraser
    } else {
        Icon::Calc
    };
    (icon, false)
}

fn layout_singleline_truncated(
    painter: &egui::Painter,
    text: &str,
    font: FontId,
    color: Color32,
    max_w: f32,
) -> Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_owned(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(max_w.max(1.0));
    painter.layout_job(job)
}

/// 采样 CELLAN 品牌极光色带（Indigo -> Sky -> Emerald 循环过渡，无接缝）。
fn aurora_spectrum_color(t: f32, dark: bool) -> Color32 {
    let (indigo, sky, emerald) = if dark {
        (
            Color32::from_rgb(129, 140, 248), // #818CF8
            Color32::from_rgb(56, 189, 248),  // #38BDF8
            Color32::from_rgb(52, 211, 153),  // #34D399
        )
    } else {
        (
            Color32::from_rgb(99, 102, 241),  // #6366F1
            Color32::from_rgb(14, 165, 233),  // #0EA5E9
            Color32::from_rgb(16, 185, 129),  // #10B981
        )
    };
    let u = t.rem_euclid(1.0);
    if u < 1.0 / 3.0 {
        indigo.lerp_to_gamma(sky, u * 3.0)
    } else if u < 2.0 / 3.0 {
        sky.lerp_to_gamma(emerald, (u - 1.0 / 3.0) * 3.0)
    } else {
        emerald.lerp_to_gamma(indigo, (u - 2.0 / 3.0) * 3.0)
    }
}

/// 绘制 AI 运行/思考态顶部极光呼吸流光细条（高对比使用静态 `pal.accent`，`SC_SHOT` 使用静态渐变）。
fn paint_ai_aurora_shimmer_bar(
    painter: &egui::Painter,
    rect: Rect,
    pal: crate::theme::ThemePalette,
    anim_t: f64,
) {
    if rect.width() <= 2.0 || rect.height() <= 0.5 {
        return;
    }
    if pal.theme == crate::theme::AppTheme::HighContrast {
        painter.rect_filled(rect, 0.0, pal.accent);
        return;
    }
    let dark = pal.theme.is_dark();
    let static_mode = crate::debug_flags::shot();
    let phase = if static_mode {
        0.0_f32
    } else {
        (anim_t * 0.42) as f32
    };
    let breath = if static_mode {
        0.86_f32
    } else {
        0.72 + 0.28 * (0.5 + 0.5 * (anim_t * 2.6).sin()) as f32
    };
    let crest_pos = (phase * 1.4).rem_euclid(1.0);
    let highlight = if dark {
        Color32::from_rgb(224, 242, 254)
    } else {
        Color32::from_rgb(240, 249, 255)
    };

    const SEGMENTS: usize = 20;
    let mut mesh = egui::epaint::Mesh::default();
    for k in 0..=SEGMENTS {
        let frac = k as f32 / SEGMENTS as f32;
        let x = rect.left() + frac * rect.width();
        let mut col = aurora_spectrum_color(frac * 0.85 - phase, dark);
        if !static_mode {
            let d = (frac - crest_pos).abs();
            let wrap_d = d.min(1.0 - d);
            let crest = (1.0 - (wrap_d / 0.22).min(1.0)).powi(2);
            if crest > 0.01 {
                col = col.lerp_to_gamma(highlight, 0.24 * crest);
            }
        }
        let final_col = ui_kit::lerp_color(Color32::TRANSPARENT, col, breath);
        mesh.colored_vertex(egui::pos2(x, rect.top()), final_col);
        mesh.colored_vertex(egui::pos2(x, rect.bottom()), final_col);
    }
    for k in 0..SEGMENTS as u32 {
        let base = k * 2;
        mesh.add_triangle(base, base + 2, base + 3);
        mesh.add_triangle(base, base + 3, base + 1);
    }
    painter.add(egui::Shape::mesh(mesh));
}

fn paint_tiny_check(painter: &egui::Painter, c: egui::Pos2, col: Color32) {
    let st = Stroke::new(1.4_f32, col);
    painter.line_segment(
        [egui::pos2(c.x - 3.4, c.y + 0.2), egui::pos2(c.x - 0.9, c.y + 2.7)],
        st,
    );
    painter.line_segment(
        [egui::pos2(c.x - 0.9, c.y + 2.7), egui::pos2(c.x + 3.6, c.y - 2.3)],
        st,
    );
}

fn paint_tiny_spinner(painter: &egui::Painter, c: egui::Pos2, col: Color32, anim_t: f64) {
    const DOTS: usize = 6;
    let r = 4.2_f32;
    let phase = (anim_t * 6.0) as f32;
    for i in 0..DOTS {
        let angle = (i as f32 / DOTS as f32) * std::f32::consts::TAU + phase;
        let alpha = 0.28 + 0.72 * ((i as f32 + 1.0) / DOTS as f32);
        let pos = egui::pos2(c.x + r * angle.cos(), c.y + r * angle.sin());
        painter.circle_filled(pos, 1.25, col.gamma_multiply(alpha));
    }
}

fn paint_streaming_dots(painter: &egui::Painter, rect: Rect, col: Color32, anim_t: f64) {
    let shot = crate::debug_flags::shot();
    for k in 0..3 {
        let wave = if shot {
            0.55 + 0.2 * k as f32
        } else {
            (0.32 + 0.68 * (0.5 + 0.5 * (anim_t * 5.0 - k as f64 * 0.95).sin())) as f32
        };
        let x = rect.left() + 4.0 + k as f32 * 7.0;
        let y = rect.center().y - if shot { 0.0 } else { (wave - 0.5) * 2.0 };
        painter.circle_filled(egui::pos2(x, y), 2.1, col.gamma_multiply(wave));
    }
}

fn paint_tiny_warn_triangle(painter: &egui::Painter, center: egui::Pos2, col: Color32) {
    let top = egui::pos2(center.x, center.y - 3.6);
    let bl = egui::pos2(center.x - 3.8, center.y + 3.2);
    let br = egui::pos2(center.x + 3.8, center.y + 3.2);
    let st = Stroke::new(1.1_f32, col);
    painter.line_segment([top, bl], st);
    painter.line_segment([bl, br], st);
    painter.line_segment([br, top], st);
    painter.line_segment(
        [
            egui::pos2(center.x, center.y - 1.3),
            egui::pos2(center.x, center.y + 0.9),
        ],
        Stroke::new(1.1_f32, col),
    );
    painter.circle_filled(egui::pos2(center.x, center.y + 2.1), 0.65, col);
}

fn render_turbo_confirm_banner(
    ui: &mut egui::Ui,
    pal: crate::theme::ThemePalette,
    id_salt: &str,
    persisted_mode: AiExecutionMode,
) -> Option<bool> {
    let mut decision = None;
    let short = ui.available_height() < 150.0;
    let banner = egui::Frame::NONE
        .fill(pal.err_bg)
        .stroke(Stroke::new(1.0_f32, pal.err_border()))
        .corner_radius(8.0)
        .shadow(ui_kit::card_shadow(pal, 4, 1))
        .inner_margin(egui::Margin {
            left: 12,
            right: 10,
            top: if short { 3 } else { 8 },
            bottom: if short { 3 } else { 8 },
        })
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(80.0));
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                let (ir, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
                ui_icons::draw(ui.painter(), ir, Icon::InvalidCircle, pal.err_fg);
                ui.label(
                    egui::RichText::new(crate::i18n::pick(
                        "本次会话跳过确认？",
                        "Skip prompts for this session?",
                    ))
                    .font(ui_kit::medium_in(ui.ctx(), 12.0))
                    .color(pal.err_fg),
                );
            });
            // Keep both actions reachable. Only the explanation scrolls when
            // the panel is extremely short.
            let max_h = (ui.available_height() - 42.0).max(18.0);
            egui::ScrollArea::vertical()
                .id_salt((id_salt, "risk_details"))
                .min_scrolled_height(16.0)
                .auto_shrink([false, true])
                .max_height(max_h)
                .show(ui, |ui| {
                    let detail = if crate::i18n::is_en() {
                        format!(
                            "AI can delete rows, columns, charts, pivots and comments, clear data, remove duplicates, overwrite cells and export files without asking. Restart to restore {}.",
                            ai_mode_ui_label(persisted_mode)
                        )
                    } else {
                        format!(
                            "AI 会直接删除行列、清空数据、去重、批量覆盖、删除图表、透视表和批注，或导出文件。重启后恢复「{}」。",
                            persisted_mode.label()
                        )
                    };
                    ui.add(egui::Label::new(egui::RichText::new(detail).size(11.0).color(pal.text)).wrap());
                });
            ui.push_id(id_salt, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    if ui_kit::primary_button(
                        ui,
                        crate::i18n::pick("确认跳过", "Skip prompts"),
                    )
                    .clicked()
                    {
                        decision = Some(true);
                    }
                    if ui_kit::secondary_button(ui, crate::i18n::pick("取消", "Cancel")).clicked() {
                        decision = Some(false);
                    }
                });
            });
        });
    let r = banner.response.rect;
    ui.painter().rect_filled(
        Rect::from_min_max(
            egui::pos2(r.left() + 1.0, r.top() + 5.0),
            egui::pos2(r.left() + 4.0, r.bottom() - 5.0),
        ),
        1.5,
        pal.err_fg,
    );
    decision
}

#[allow(clippy::too_many_arguments)]
fn ai_welcome_prompt_card(
    ui: &mut egui::Ui,
    id: egui::Id,
    width: f32,
    icon: Icon,
    title: &str,
    desc: &str,
    tile_bg: Color32,
    tile_border: Color32,
    tile_fg: Color32,
    pal: crate::theme::ThemePalette,
) -> egui::Response {
    let (slot, resp) = ui.allocate_exact_size(Vec2::new(width, 54.0), Sense::click());
    let hover_t = ui_kit::anim_bool(ui.ctx(), id.with("h"), resp.hovered(), 0.12);
    let lift = if pal.theme == crate::theme::AppTheme::HighContrast {
        0.0
    } else {
        -1.2 * hover_t
    };
    let card_r = slot.translate(Vec2::new(0.0, lift));

    let shadow_y = egui::lerp(1.0_f32..=3.0_f32, hover_t).round() as i8;
    let shadow_blur = egui::lerp(5.0_f32..=10.0_f32, hover_t).round() as u8;
    let shadow = ui_kit::card_shadow(pal, shadow_blur, shadow_y);
    if shadow != egui::epaint::Shadow::NONE {
        ui.painter()
            .add(shadow.as_shape(card_r, egui::CornerRadius::same(crate::tokens::surface::CARD_R)));
    }

    let bg = if resp.is_pointer_button_down_on() {
        pal.hover
    } else if hover_t > 0.01 && pal.theme != crate::theme::AppTheme::HighContrast {
        let hover_tint = if pal.theme.is_dark() {
            pal.hover
        } else {
            pal.card_bg.lerp_to_gamma(pal.accent_tint, 0.14)
        };
        ui_kit::lerp_color(pal.card_bg, hover_tint, hover_t)
    } else {
        pal.card_bg
    };
    let border_col = ui_kit::lerp_color(pal.card_border, pal.accent, hover_t);
    let border_w = egui::lerp(1.0_f32..=1.25_f32, hover_t);
    ui.painter().rect(
        card_r,
        f32::from(crate::tokens::surface::CARD_R),
        bg,
        Stroke::new(border_w, border_col),
        egui::StrokeKind::Inside,
    );

    // 左侧语义图标方块
    let tile_r = Rect::from_center_size(
        egui::pos2(card_r.left() + 26.0, card_r.center().y),
        Vec2::splat(32.0),
    );
    ui.painter().rect(
        tile_r,
        8.0,
        tile_bg,
        Stroke::new(1.0_f32, tile_border),
        egui::StrokeKind::Inside,
    );
    ui_icons::draw_excel(
        ui.painter(),
        tile_r.shrink(7.5),
        icon,
        tile_fg,
        true,
    );

    // 中部两行文字：主标题 + 简明说明（单遍截断排版，杜绝二分 layout_no_wrap）
    let text_left = card_r.left() + 50.0;
    let text_max_w = (card_r.width() - 82.0).max(40.0);
    let title_font = ui_kit::medium_in(ui.ctx(), 12.0);
    let title_g = layout_singleline_truncated(ui.painter(), title, title_font, pal.text, text_max_w);
    let title_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(text_left, card_r.center().y - 8.5), title_g.size())
        .min;
    ui.painter().galley(title_pos, title_g, pal.text);
    let desc_font = FontId::proportional(11.0);
    let desc_g = layout_singleline_truncated(ui.painter(), desc, desc_font, pal.text_weak, text_max_w);
    let desc_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(text_left, card_r.center().y + 8.5), desc_g.size())
        .min;
    ui.painter().galley(desc_pos, desc_g, pal.text_weak);

    // 右侧柔和圆角箭头徽章
    let arrow_r = Rect::from_center_size(
        egui::pos2(card_r.right() - 18.0, card_r.center().y),
        Vec2::splat(20.0),
    );
    ui.painter().rect_filled(
        arrow_r,
        6.0,
        ui_kit::lerp_color(pal.surface_subtle(), pal.accent_tint, hover_t),
    );
    ui_kit::caret_right(
        ui,
        egui::pos2(arrow_r.center().x + 1.5 * hover_t, arrow_r.center().y),
        ui_kit::lerp_color(pal.text_muted, pal.accent, hover_t),
    );

    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::a11y_name(&resp, title, true, None);
    resp.on_hover_text(format!("{title}\n{desc}"))
}

fn ai_header_ghost_btn(
    ui: &mut egui::Ui,
    label: &str,
    active: bool,
    enabled: bool,
    tip: &str,
) -> egui::Response {
    let pal = crate::theme::palette();
    let font = if active && enabled {
        ui_kit::medium_in(ui.ctx(), 12.0)
    } else {
        FontId::proportional(12.0)
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), Color32::PLACEHOLDER);
    let size = Vec2::new(galley.size().x + 14.0, 24.0);
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let hover_t = ui_kit::anim_bool(
        ui.ctx(),
        ui.id().with(("ai_hdr_ghost", label)),
        enabled && resp.hovered(),
        0.11,
    );
    let bg = if !enabled {
        Color32::TRANSPARENT
    } else if active {
        pal.info_bg
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t)
    };
    let border = if !enabled {
        Stroke::NONE
    } else if active {
        Stroke::new(1.0_f32, pal.info_border())
    } else if hover_t > 0.01 {
        Stroke::new(
            1.0_f32,
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.chrome_separator(), hover_t),
        )
    } else {
        Stroke::NONE
    };
    let fg = if !enabled {
        ui_kit::disabled_color(pal)
    } else if active {
        pal.brand_ink()
    } else {
        ui_kit::lerp_color(pal.text_weak, pal.text, hover_t)
    };
    if bg != Color32::TRANSPARENT || border != Stroke::NONE {
        ui.painter()
            .rect(rect, 6.0, bg, border, egui::StrokeKind::Inside);
    }
    let text_pos = Align2::CENTER_CENTER
        .anchor_size(rect.center(), galley.size())
        .min;
    ui.painter().galley(text_pos, galley, fg);
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::a11y_name(&resp, label, enabled, Some(active));
    resp.on_hover_text(tip)
}

fn ai_send_stop_btn(ui: &mut egui::Ui, busy: bool, enabled: bool) -> egui::Response {
    let pal = crate::theme::palette();
    let label = if busy {
        crate::i18n::pick("停止", "Stop")
    } else {
        crate::i18n::pick("发送", "Send")
    };
    let font = ui_kit::medium_in(ui.ctx(), 12.0);
    let size = Vec2::new(56.0, 28.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hover_t = ui_kit::anim_bool(
        ui.ctx(),
        egui::Id::new(("ai_send_stop_hover", busy)),
        resp.hovered() && (busy || enabled),
        0.11,
    );
    let is_hc = pal.theme == crate::theme::AppTheme::HighContrast;
    let (bg, border, fg) = if busy {
        (
            ui_kit::lerp_color(pal.err_bg, pal.err_bg.lerp_to_gamma(pal.err_fg, 0.14), hover_t),
            Stroke::new(1.0_f32, pal.err_border()),
            pal.err_fg,
        )
    } else if enabled {
        let base = if resp.is_pointer_button_down_on() {
            pal.accent_hover
        } else {
            ui_kit::lerp_color(pal.accent, pal.accent_hover, hover_t)
        };
        (base, Stroke::NONE, pal.on_accent())
    } else if is_hc {
        (
            pal.page_bg,
            Stroke::new(1.0_f32, pal.card_border),
            ui_kit::disabled_color(pal),
        )
    } else {
        (
            ui_kit::lerp_color(pal.card_bg, pal.accent, if pal.theme.is_dark() { 0.22 } else { 0.14 }),
            Stroke::new(
                1.0_f32,
                ui_kit::lerp_color(pal.card_border, pal.accent, if pal.theme.is_dark() { 0.28 } else { 0.22 }),
            ),
            ui_kit::lerp_color(pal.text_weak, pal.accent, if pal.theme.is_dark() { 0.55 } else { 0.58 }),
        )
    };
    ui.painter()
        .rect(rect, 8.0, bg, border, egui::StrokeKind::Inside);
    if busy {
        ui.painter().rect_filled(
            Rect::from_center_size(egui::pos2(rect.left() + 14.0, rect.center().y), Vec2::splat(7.0)),
            1.5,
            fg,
        );
        ui.painter().text(
            egui::pos2(rect.left() + 23.0, rect.center().y),
            Align2::LEFT_CENTER,
            label,
            font,
            fg,
        );
    } else {
        ui.painter()
            .text(rect.center(), Align2::CENTER_CENTER, label, font, fg);
    }
    if resp.hovered() && (busy || enabled) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::a11y_name(&resp, label, busy || enabled, None);
    resp.on_hover_text(if busy {
        "停止当前生成"
    } else {
        "发送消息 (Enter 发送 · Shift+Enter 换行)"
    })
}

fn ai_micro_action(
    ui: &mut egui::Ui,
    id: egui::Id,
    icon: Icon,
    label: &str,
    accent_style: bool,
    tip: &str,
) -> egui::Response {
    let pal = crate::theme::palette();
    let font = FontId::proportional(11.0);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), Color32::PLACEHOLDER);
    let size = Vec2::new(galley.size().x + 26.0, 22.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hover_t = ui_kit::anim_bool(ui.ctx(), id.with("h"), resp.hovered(), 0.11);
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else if accent_style {
        ui_kit::lerp_color(Color32::TRANSPARENT, pal.accent_tint, hover_t)
    } else {
        ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t)
    };
    let fg = if accent_style {
        pal.accent
    } else {
        ui_kit::lerp_color(pal.text_weak, pal.text, hover_t)
    };
    let border = if accent_style {
        Stroke::new(1.0_f32, pal.accent_border())
    } else if hover_t > 0.01 {
        Stroke::new(
            1.0_f32,
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.chrome_separator(), hover_t),
        )
    } else {
        Stroke::NONE
    };
    if bg != Color32::TRANSPARENT || border != Stroke::NONE {
        ui.painter()
            .rect(rect, 5.0, bg, border, egui::StrokeKind::Inside);
    }
    let ir = Rect::from_center_size(
        egui::pos2(rect.left() + 10.0, rect.center().y),
        Vec2::splat(12.0),
    );
    ui_icons::draw(ui.painter(), ir, icon, fg);
    let text_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 19.0, rect.center().y), galley.size())
        .min;
    ui.painter().galley(text_pos, galley, fg);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::a11y_name(&resp, label, true, None);
    resp.on_hover_text(tip)
}

fn attachment_icon_for_entry(path: &std::path::Path, is_file: bool) -> Icon {
    if is_file {
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);
        match ext.as_deref() {
            Some("png" | "jpg" | "jpeg" | "gif" | "bmp" | "webp" | "ico" | "tiff") => Icon::Image,
            Some("xlsx" | "xlsm" | "xls" | "xlsb" | "csv" | "tsv" | "ods" | "et") => Icon::Sheet,
            _ => Icon::DocLink,
        }
    } else {
        Icon::Open
    }
}

fn is_openable_spreadsheet_file(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| {
            [
                "xlsx", "xlsm", "xltx", "xltm", "xls", "xlsb", "et", "ett", "ods", "csv", "tsv",
            ]
            .iter()
            .any(|kind| ext.eq_ignore_ascii_case(kind))
        })
}

fn format_byte_size_short(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

pub(crate) fn reveal_file_in_explorer(path: &std::path::Path) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let raw = path.to_string_lossy();
        let clean = raw
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| raw.strip_prefix(r"\\?\").map(str::to_owned))
            .unwrap_or_else(|| raw.into_owned());
        let mut cmd = std::process::Command::new("explorer.exe");
        if path.exists() {
            cmd.raw_arg(format!("/select,\"{}\"", clean.replace('"', "")));
        } else if let Some(parent) = path.parent() {
            cmd.arg(parent);
        }
        let _ = cmd.spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = path;
    }
}

/// 输入盒左下角紧凑 `+` 附件入口按钮（26×26 图标按钮，与动作行统一 26px 高度）。
fn ai_attach_plus_btn(
    ui: &mut egui::Ui,
    id: egui::Id,
    active: bool,
    enabled: bool,
    tip: &str,
) -> egui::Response {
    let pal = crate::theme::palette();
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(Vec2::splat(26.0), sense);
    let hover_t = ui_kit::anim_bool(ui.ctx(), id.with("h"), enabled && resp.hovered(), 0.11);
    let bg = if !enabled {
        pal.surface_subtle()
    } else if active {
        pal.accent_tint
    } else if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(pal.surface_subtle(), pal.hover, hover_t)
    };
    let border = if !enabled {
        pal.card_border
    } else if active {
        pal.accent
    } else {
        ui_kit::lerp_color(pal.card_border, pal.accent_border(), hover_t)
    };
    let icon_fg = if !enabled {
        pal.text_muted
    } else if active {
        pal.accent
    } else {
        ui_kit::lerp_color(pal.text_weak, pal.text, hover_t)
    };
    ui.painter().rect(
        rect,
        6.0,
        bg,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let ir = Rect::from_center_size(rect.center(), Vec2::splat(13.0));
    ui_icons::draw(ui.painter(), ir, Icon::Plus, icon_fg);
    if enabled && resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::a11y_name(&resp, "添加文件或文件夹", enabled, Some(active));
    resp.on_hover_text(tip)
}

fn ai_attach_menu_row(
    ui: &mut egui::Ui,
    id: egui::Id,
    icon: Icon,
    label: &str,
    tip: &str,
) -> egui::Response {
    let pal = crate::theme::palette();
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 26.0), Sense::click());
    let hover_t = ui_kit::anim_bool(ui.ctx(), id.with("h"), resp.hovered(), 0.10);
    if hover_t > 0.01 {
        ui.painter().rect_filled(
            rect,
            5.0,
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t),
        );
    }
    let ir = Rect::from_center_size(
        egui::pos2(rect.left() + 12.0, rect.center().y),
        Vec2::splat(13.0),
    );
    ui_icons::draw(
        ui.painter(),
        ir,
        icon,
        ui_kit::lerp_color(pal.brand_ink(), pal.accent, hover_t),
    );
    ui.painter().text(
        egui::pos2(rect.left() + 26.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(12.0),
        pal.text,
    );
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::a11y_name(&resp, label, true, None);
    resp.on_hover_text(tip)
}

/// 紧凑三段式执行模式切换条（手动 / 自动 / 跳过确认），统一 26px 高度，宽度严格受限不撑宽侧边栏。
fn ai_execution_mode_pill(
    ui: &mut egui::Ui,
    id: egui::Id,
    current: AiExecutionMode,
    persisted: AiExecutionMode,
    trailing_space: f32,
) -> Option<AiExecutionMode> {
    let pal = crate::theme::palette();
    let normal_font = FontId::proportional(11.0);
    let active_font = ui_kit::medium_in(ui.ctx(), 11.0);
    let pad_x = 8.0_f32;
    let outer_pad = 2.0_f32;

    let mut seg_widths = [0.0_f32; 3];
    for (i, &mode) in AiExecutionMode::ALL.iter().enumerate() {
        let g = ui.painter().layout_no_wrap(
            ai_mode_ui_label(mode).to_owned(),
            active_font.clone(),
            Color32::PLACEHOLDER,
        );
        let extra_w = if mode == AiExecutionMode::Turbo {
            16.0
        } else {
            0.0
        };
        seg_widths[i] = (g.size().x + extra_w + pad_x * 2.0).ceil();
    }
    let natural_w = seg_widths.iter().sum::<f32>() + outer_pad * 2.0;
    let max_row_w = if trailing_space > 0.0 {
        (ui.available_width() - trailing_space).max(96.0)
    } else {
        // Settings use horizontal_wrapped, so the whole control can move to a new row.
        ui.max_rect().width().max(96.0)
    };
    let pill_w = natural_w.min(max_row_w);
    let scale = if natural_w > pill_w {
        (pill_w - outer_pad * 2.0) / seg_widths.iter().sum::<f32>().max(1.0)
    } else {
        1.0
    };

    let (outer, _) = ui.allocate_exact_size(Vec2::new(pill_w, 26.0), Sense::hover());
    ui.painter().rect(
        outer,
        6.0,
        pal.surface_subtle(),
        Stroke::new(1.0_f32, pal.card_border),
        egui::StrokeKind::Inside,
    );

    let mut clicked_mode = None;
    let mut x = outer.left() + outer_pad;
    for (i, &mode) in AiExecutionMode::ALL.iter().enumerate() {
        let w = if i == 2 {
            (outer.right() - outer_pad - x).max(20.0)
        } else {
            (seg_widths[i] * scale).max(20.0)
        };
        let seg_rect = Rect::from_min_max(
            egui::pos2(x, outer.top() + outer_pad),
            egui::pos2(x + w, outer.bottom() - outer_pad),
        );
        x += w;

        let seg_resp = ui.interact(seg_rect, id.with(i), Sense::click());
        let is_active = mode == current;
        let is_turbo = mode == AiExecutionMode::Turbo;
        let (bg, border, fg) = if is_active {
            match mode {
                AiExecutionMode::Confirm => (
                    if pal.theme.is_dark() { pal.card_bg } else { pal.grid_bg },
                    Some(pal.card_border),
                    pal.text,
                ),
                AiExecutionMode::Auto => (pal.accent_tint, Some(pal.accent), pal.accent),
                AiExecutionMode::Turbo => (pal.err_bg, Some(pal.err_border()), pal.err_fg),
            }
        } else if seg_resp.hovered() {
            if is_turbo {
                (pal.warn_bg, Some(pal.warn_border()), pal.warn_fg)
            } else {
                (pal.hover, None, pal.text)
            }
        } else {
            (Color32::TRANSPARENT, None, pal.text_weak)
        };
        if bg != Color32::TRANSPARENT || border.is_some() {
            ui.painter().rect(
                seg_rect,
                4.0,
                bg,
                border.map_or(Stroke::NONE, |c| Stroke::new(1.0_f32, c)),
                egui::StrokeKind::Inside,
            );
        }
        let lbl = ai_mode_ui_label(mode);
        let font = if is_active {
            active_font.clone()
        } else {
            normal_font.clone()
        };
        let warning_w = if is_turbo { 15.0 } else { 0.0 };
        let mut job = egui::text::LayoutJob::simple_singleline(lbl.to_owned(), font, fg);
        job.wrap = egui::text::TextWrapping::truncate_at_width(
            (seg_rect.width() - warning_w - 4.0).max(1.0),
        );
        let text = ui.painter().layout_job(job);
        let start_x = seg_rect.center().x - (warning_w + text.size().x) * 0.5;
        if is_turbo {
            let warn_ink = if is_active {
                pal.err_fg
            } else if seg_resp.hovered() {
                pal.warn_fg
            } else {
                pal.text_weak
            };
            paint_tiny_warn_triangle(
                ui.painter(),
                egui::pos2(start_x + 4.5, seg_rect.center().y),
                warn_ink,
            );
        }
        let pos = egui::pos2(start_x + warning_w, seg_rect.center().y - text.size().y * 0.5);
        ui.painter().galley(pos, text, fg);
        if seg_resp.hovered() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui_kit::a11y_name(&seg_resp, lbl, true, Some(is_active));
        let tip = if is_active && !is_turbo && mode != persisted {
            format!(
                "{}\n{}",
                ai_mode_ui_tip(mode),
                crate::i18n::pick(
                    "当前仅本次会话生效（未保存为默认）；再次点击即可保存为默认模式。",
                    "Active for this session only (not saved as default); click again to save as default.",
                ),
            )
        } else {
            ai_mode_ui_tip(mode).to_owned()
        };
        if seg_resp.on_hover_text(tip).clicked()
            && (!is_active || (!is_turbo && mode != persisted))
        {
            clicked_mode = Some(mode);
        }
    }
    clicked_mode
}

/// 简洁附件标签（24px 舒适高度 + 图标 + 文件/文件夹名 + 可悬停 × 移除按钮）。
fn ai_attachment_chip(
    ui: &mut egui::Ui,
    id: egui::Id,
    icon: Icon,
    name: &str,
    is_output: bool,
    can_remove: bool,
    hover_text: &str,
) -> bool {
    let pal = crate::theme::palette();
    let font = FontId::proportional(11.0);
    let close_w = if can_remove { 22.0 } else { 8.0 };
    let avail_chip_w = ui.available_width().max(76.0);
    let max_name_w = 144.0_f32.min((avail_chip_w - 24.0 - close_w).max(16.0));
    let name_g = layout_singleline_truncated(ui.painter(), name, font, pal.text, max_name_w);
    let chip_w = (24.0 + name_g.size().x + close_w).min(avail_chip_w);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(chip_w, 24.0), Sense::hover());

    let (bg, border, icon_fg) = if is_output {
        (pal.warn_bg, pal.warn_border(), pal.warn_fg)
    } else {
        (pal.info_bg, pal.accent_border(), pal.brand_ink())
    };
    ui.painter().rect(
        rect,
        6.0,
        bg,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let ir = Rect::from_center_size(
        egui::pos2(rect.left() + 12.0, rect.center().y),
        Vec2::splat(12.0),
    );
    ui_icons::draw(ui.painter(), ir, icon, icon_fg);
    let x = rect.left() + 22.0;
    let name_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(x, rect.center().y), name_g.size())
        .min;
    ui.painter().galley(name_pos, name_g, pal.text);

    let mut removed = false;
    if can_remove {
        let close_rect = Rect::from_center_size(
            egui::pos2(rect.right() - 11.0, rect.center().y),
            Vec2::splat(18.0),
        );
        let close_resp = ui.interact(close_rect, id.with("rm"), Sense::click());
        let close_hov = close_resp.hovered();
        if close_hov || close_resp.is_pointer_button_down_on() {
            ui.painter().rect_filled(close_rect, 4.0, pal.err_bg);
        }
        let x_fg = if close_hov {
            pal.err_fg
        } else {
            pal.text_weak
        };
        ui_icons::draw_mono(ui.painter(), close_rect.shrink(4.0), Icon::Close, x_fg);
        if close_hov {
            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        }
        ui_kit::a11y_name(&close_resp, &format!("移除 {name}"), true, None);
        if close_resp.clicked() {
            removed = true;
        }
        close_resp.on_hover_text(format!("移除 {name}"));
    }
    resp.on_hover_text(hover_text);
    removed
}

fn ai_quick_action_chip(
    ui: &mut egui::Ui,
    id: egui::Id,
    icon: Icon,
    label: &str,
    tip: &str,
) -> egui::Response {
    let pal = crate::theme::palette();
    let font = FontId::proportional(11.0);
    let max_w = ui.available_width().max(84.0);
    let max_txt_w = (max_w - 28.0).max(40.0);
    let galley = layout_singleline_truncated(ui.painter(), label, font, pal.text, max_txt_w);
    let size = Vec2::new((galley.size().x + 26.0).min(max_w), 24.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let hover_t = ui_kit::anim_bool(ui.ctx(), id.with("h"), resp.hovered(), 0.11);
    let bg = if resp.is_pointer_button_down_on() {
        pal.pressed
    } else {
        ui_kit::lerp_color(pal.info_bg, pal.accent_tint, hover_t)
    };
    let border = ui_kit::lerp_color(pal.accent_border(), pal.accent, hover_t);
    let icon_fg = ui_kit::lerp_color(pal.brand_ink(), pal.accent, hover_t);
    ui.painter().rect(
        rect,
        6.0,
        bg,
        Stroke::new(1.0_f32, border),
        egui::StrokeKind::Inside,
    );
    let ir = Rect::from_center_size(
        egui::pos2(rect.left() + 10.0, rect.center().y),
        Vec2::splat(12.0),
    );
    ui_icons::draw(ui.painter(), ir, icon, icon_fg);
    let text_pos = Align2::LEFT_CENTER
        .anchor_size(egui::pos2(rect.left() + 19.0, rect.center().y), galley.size())
        .min;
    ui.painter().galley(text_pos, galley, pal.text);
    if resp.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    ui_kit::a11y_name(&resp, label, true, None);
    resp.on_hover_text(tip)
}

fn icon_for_tool_name(tool_name: &str, summary: &str) -> Icon {
    match tool_name {
        "run_python" => Icon::Code,
        "load_skill" | "list_skills" => Icon::FnBook,
        "inspect_workbook" | "read_range" | "manage_sheet" => Icon::Sheet,
        "search_cells" => Icon::Find,
        "eval_preview" | "fill_formula_range" => Icon::Fx,
        "set_cells" | "apply_workbook_patch" => Icon::PasteValues123,
        "style_range" => Icon::Brush,
        "manage_comments" => Icon::Comment,
        "manage_chart" => Icon::Chart,
        "manage_pivot" => Icon::Pivot,
        "manage_rules" => Icon::Filter,
        "structural_edit" => Icon::InsertCell,
        _ => classify_tool_log(summary).0,
    }
}

fn draw_timeline_mono_box(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    text: &str,
    max_height: f32,
    pal: crate::theme::ThemePalette,
) {
    let is_long = text.lines().count() > 8 || text.len() > 480;
    egui::Frame::NONE
        .fill(pal.grid_bg)
        .stroke(Stroke::new(1.0_f32, pal.card_border))
        .corner_radius(f32::from(crate::tokens::surface::CONTROL_R))
        .inner_margin(egui::Margin::symmetric(7, 5))
        .show(ui, |ui| {
            ui.set_width((ui.available_width() - 2.0).max(48.0));
            if is_long {
                egui::ScrollArea::vertical()
                    .id_salt(id_salt)
                    .max_height(max_height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(text)
                                    .font(FontId::monospace(11.0))
                                    .color(pal.text),
                            )
                            .selectable(true)
                            .wrap(),
                        );
                    });
            } else {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text)
                            .font(FontId::monospace(11.0))
                            .color(pal.text),
                    )
                    .selectable(true)
                    .wrap(),
                );
            }
        });
}

fn draw_ai_timeline_list(
    ui: &mut egui::Ui,
    msg_idx: usize,
    timeline: &[AiTimelineEntry],
    inner_card_w: f32,
    pal: crate::theme::ThemePalette,
    anim_t: f64,
) -> Option<usize> {
    let mut toggled: Option<usize> = None;
    let sub_w = (inner_card_w - 18.0).max(60.0);
    for (ti, entry) in timeline.iter().enumerate() {
        match &entry.kind {
            AiTimelineKind::Reasoning {
                item_id,
                round,
                text,
                char_count,
                live,
            } => {
                let border_col = if *live {
                    pal.accent_border()
                } else {
                    pal.chrome_separator()
                };
                let frame_resp = egui::Frame::NONE
                    .fill(pal.surface_subtle())
                    .stroke(Stroke::new(1.0_f32, border_col))
                    .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                    .inner_margin(egui::Margin {
                        left: 10,
                        right: 8,
                        top: 4,
                        bottom: 4,
                    })
                    .show(ui, |ui| {
                        ui.set_width(sub_w);
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let (hdr, resp) =
                            ui.allocate_exact_size(Vec2::new(sub_w, 20.0), Sense::click());
                        let hover_t = ui_kit::anim_bool(
                            ui.ctx(),
                            egui::Id::new(("ai_tl_reason_hdr", msg_idx, ti)),
                            resp.hovered(),
                            0.10,
                        );
                        if hover_t > 0.01 {
                            ui.painter().rect_filled(
                                hdr,
                                4.0,
                                ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t),
                            );
                        }
                        let left_c = egui::pos2(hdr.left() + 7.0, hdr.center().y);
                        if *live {
                            paint_tiny_spinner(ui.painter(), left_c, pal.accent, anim_t);
                        } else {
                            ui_icons::draw(
                                ui.painter(),
                                Rect::from_center_size(left_c, Vec2::splat(12.0)),
                                Icon::AiSparkle,
                                pal.text_weak,
                            );
                        }
                        let char_count = *char_count;
                        let lbl = if crate::i18n::is_en() {
                            if *live {
                                if char_count > 0 {
                                    format!("Thinking · Round {round} (~{char_count} chars)")
                                } else {
                                    format!("Thinking · Round {round}")
                                }
                            } else {
                                format!("Reasoning · Round {round} (~{char_count} chars)")
                            }
                        } else if *live {
                            if char_count > 0 {
                                format!("正在思考 · 第 {round} 轮（约 {char_count} 字）")
                            } else {
                                format!("正在思考 · 第 {round} 轮")
                            }
                        } else {
                            format!("思考过程 · 第 {round} 轮（约 {char_count} 字）")
                        };
                        let hdr_fg = if *live {
                            pal.accent
                        } else {
                            ui_kit::lerp_color(pal.text_weak, pal.text, hover_t)
                        };
                        let hdr_font = ui_kit::medium_in(ui.ctx(), 11.0);
                        let hdr_galley = layout_singleline_truncated(
                            ui.painter(),
                            &lbl,
                            hdr_font,
                            hdr_fg,
                            (sub_w - 32.0).max(40.0),
                        );
                        let clipped = hdr_galley.elided;
                        let hdr_h = hdr_galley.size().y;
                        ui.painter().galley(
                            egui::pos2(hdr.left() + 18.0, hdr.center().y - hdr_h * 0.5),
                            hdr_galley,
                            hdr_fg,
                        );
                        let caret_pos = egui::pos2(hdr.right() - 7.0, hdr.center().y);
                        if entry.expanded {
                            ui_kit::caret(ui, caret_pos, hdr_fg);
                        } else {
                            ui_kit::caret_right(ui, caret_pos, hdr_fg);
                        }
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            toggled = Some(ti);
                        }
                        if clipped {
                            resp.on_hover_text(&lbl);
                        }
                        if entry.expanded {
                            let (div, _) =
                                ui.allocate_exact_size(Vec2::new(sub_w, 1.0), Sense::hover());
                            ui.painter()
                                .rect_filled(div, 0.0, pal.chrome_separator());
                            if text.is_empty() && *live {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(crate::i18n::pick(
                                            "正在推演思路…",
                                            "Thinking…",
                                        ))
                                        .size(12.0)
                                        .color(pal.text_muted),
                                    )
                                    .wrap(),
                                );
                            } else if text.lines().count() > 6 || char_count > 320 {
                                egui::ScrollArea::vertical()
                                    .id_salt(("ai_tl_reason_scroll", msg_idx, ti, *item_id))
                                    .max_height(150.0)
                                    .stick_to_bottom(*live)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        render_streaming_text_blocks(
                                            ui,
                                            text.as_str(),
                                            12.0,
                                            pal.text_weak,
                                        );
                                    });
                            } else {
                                render_streaming_text_blocks(
                                    ui,
                                    text.as_str(),
                                    12.0,
                                    pal.text_weak,
                                );
                            }
                        }
                    });
                if entry.expanded || *live {
                    let r = frame_resp.response.rect;
                    ui.painter().rect_filled(
                        Rect::from_min_max(
                            egui::pos2(r.left() + 2.0, r.top() + 5.0),
                            egui::pos2(r.left() + 4.5, r.bottom() - 5.0),
                        ),
                        1.2,
                        pal.accent_border(),
                    );
                }
            }
            AiTimelineKind::ToolCall {
                call_id,
                tool_name,
                title,
                arguments_json,
                python_code,
                python_meta,
                status,
                output_summary,
                output_detail,
                duration_ms,
                live_progress,
            } => {
                let (fill, stroke) = match status {
                    AiTimelineToolStatus::Running => (pal.info_bg, pal.accent_border()),
                    AiTimelineToolStatus::Ok => (pal.surface_subtle(), pal.chrome_separator()),
                    AiTimelineToolStatus::Error => (pal.err_bg, pal.err_border()),
                    AiTimelineToolStatus::Denied => (pal.warn_bg, pal.warn_border()),
                };
                egui::Frame::NONE
                    .fill(fill)
                    .stroke(Stroke::new(1.0_f32, stroke))
                    .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width(sub_w);
                        ui.spacing_mut().item_spacing.y = 5.0;
                        let primary_txt = match status {
                            AiTimelineToolStatus::Running => live_progress
                                .as_deref()
                                .filter(|s| !s.is_empty())
                                .unwrap_or(title.as_str()),
                            _ => {
                                if !output_summary.trim().is_empty() {
                                    output_summary.as_str()
                                } else {
                                    title.as_str()
                                }
                            }
                        };
                        let (hdr, resp) =
                            ui.allocate_exact_size(Vec2::new(sub_w, 22.0), Sense::click());
                        let hover_t = ui_kit::anim_bool(
                            ui.ctx(),
                            egui::Id::new(("ai_tl_tool_hdr", msg_idx, ti)),
                            resp.hovered(),
                            0.10,
                        );
                        if hover_t > 0.01 {
                            ui.painter().rect_filled(
                                hdr,
                                4.0,
                                ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t),
                            );
                        }
                        let st_c = egui::pos2(hdr.left() + 7.0, hdr.center().y);
                        match status {
                            AiTimelineToolStatus::Running => {
                                paint_tiny_spinner(ui.painter(), st_c, pal.accent, anim_t);
                            }
                            AiTimelineToolStatus::Ok => {
                                paint_tiny_check(ui.painter(), st_c, pal.accent);
                            }
                            AiTimelineToolStatus::Error => {
                                ui_icons::draw(
                                    ui.painter(),
                                    Rect::from_center_size(st_c, Vec2::splat(12.0)),
                                    Icon::InvalidCircle,
                                    pal.err_fg,
                                );
                            }
                            AiTimelineToolStatus::Denied => {
                                paint_tiny_warn_triangle(ui.painter(), st_c, pal.warn_fg);
                            }
                        }
                        let icon_col = match status {
                            AiTimelineToolStatus::Error => pal.err_fg,
                            AiTimelineToolStatus::Denied => pal.warn_fg,
                            _ => pal.text_weak,
                        };
                        let tool_ic_c = egui::pos2(hdr.left() + 21.0, hdr.center().y);
                        ui_icons::draw_excel(
                            ui.painter(),
                            Rect::from_center_size(tool_ic_c, Vec2::splat(12.0)),
                            icon_for_tool_name(tool_name, primary_txt),
                            icon_col,
                            true,
                        );
                        let dur_label = if *duration_ms > 0
                            || *status != AiTimelineToolStatus::Running
                        {
                            Some(format_timeline_duration_ms(*duration_ms))
                        } else {
                            None
                        };
                        let dur_font = FontId::monospace(10.0);
                        let dur_w = if let Some(ref d) = dur_label {
                            let dur_galley = ui.painter().layout_no_wrap(
                                d.clone(),
                                dur_font,
                                pal.text_muted,
                            );
                            let sz = dur_galley.size();
                            ui.painter().galley(
                                egui::pos2(hdr.right() - 16.0 - sz.x, hdr.center().y - sz.y * 0.5),
                                dur_galley,
                                pal.text_muted,
                            );
                            sz.x + 8.0
                        } else {
                            0.0
                        };
                        let caret_col = match status {
                            AiTimelineToolStatus::Error => pal.err_fg,
                            AiTimelineToolStatus::Denied => pal.warn_fg,
                            _ => pal.text_weak,
                        };
                        let caret_pos = egui::pos2(hdr.right() - 7.0, hdr.center().y);
                        if entry.expanded {
                            ui_kit::caret(ui, caret_pos, caret_col);
                        } else {
                            ui_kit::caret_right(ui, caret_pos, caret_col);
                        }
                        let max_txt_w = (sub_w - 32.0 - dur_w - 18.0).max(36.0);
                        let title_fg = match status {
                            AiTimelineToolStatus::Error => pal.err_fg,
                            AiTimelineToolStatus::Denied => pal.warn_fg,
                            AiTimelineToolStatus::Running => pal.accent,
                            AiTimelineToolStatus::Ok => pal.text,
                        };
                        let title_galley = layout_singleline_truncated(
                            ui.painter(),
                            primary_txt,
                            FontId::proportional(12.0),
                            title_fg,
                            max_txt_w,
                        );
                        let clipped = title_galley.elided;
                        let title_h = title_galley.size().y;
                        ui.painter().galley(
                            egui::pos2(hdr.left() + 31.0, hdr.center().y - title_h * 0.5),
                            title_galley,
                            title_fg,
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            toggled = Some(ti);
                        }
                        if clipped {
                            resp.on_hover_text(primary_txt);
                        }
                        if entry.expanded {
                            let (div, _) =
                                ui.allocate_exact_size(Vec2::new(sub_w, 1.0), Sense::hover());
                            ui.painter()
                                .rect_filled(div, 0.0, pal.chrome_separator());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 2.0);
                                ui.label(
                                    egui::RichText::new(tool_name)
                                        .font(FontId::monospace(11.0))
                                        .color(pal.text_weak),
                                );
                                let (st_txt, st_col) = match status {
                                    AiTimelineToolStatus::Running => {
                                        (crate::i18n::pick("执行中", "Running"), pal.accent)
                                    }
                                    AiTimelineToolStatus::Ok => {
                                        (crate::i18n::pick("已完成", "OK"), pal.brand_ink())
                                    }
                                    AiTimelineToolStatus::Error => {
                                        (crate::i18n::pick("执行失败", "Error"), pal.err_fg)
                                    }
                                    AiTimelineToolStatus::Denied => {
                                        (crate::i18n::pick("已拒绝", "Denied"), pal.warn_fg)
                                    }
                                };
                                ui.label(egui::RichText::new(st_txt).size(11.0).color(st_col));
                                ui.label(
                                    egui::RichText::new(format!("耗时 {duration_ms} ms"))
                                        .size(11.0)
                                        .color(pal.text_muted),
                                );
                            });
                            if tool_name == "run_python"
                                && let Some(code) = python_code.as_deref()
                            {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "Python 代码",
                                        "Python Code",
                                    ))
                                    .font(ui_kit::medium_in(ui.ctx(), 11.0))
                                    .color(pal.text_weak),
                                );
                                draw_timeline_mono_box(
                                    ui,
                                    ("ai_tl_py_code", msg_idx, ti, call_id),
                                    code,
                                    160.0,
                                    pal,
                                );
                                if let Some(meta) = python_meta.as_deref() {
                                    ui.label(
                                        egui::RichText::new(crate::i18n::pick(
                                            "调用参数",
                                            "Arguments",
                                        ))
                                        .font(ui_kit::medium_in(ui.ctx(), 11.0))
                                        .color(pal.text_weak),
                                    );
                                    draw_timeline_mono_box(
                                        ui,
                                        ("ai_tl_py_meta", msg_idx, ti, call_id),
                                        meta,
                                        90.0,
                                        pal,
                                    );
                                }
                            } else if !arguments_json.is_empty()
                                && arguments_json != "{}"
                                && arguments_json != "null"
                            {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "调用入参",
                                        "Arguments",
                                    ))
                                    .font(ui_kit::medium_in(ui.ctx(), 11.0))
                                    .color(pal.text_weak),
                                );
                                draw_timeline_mono_box(
                                    ui,
                                    ("ai_tl_args", msg_idx, ti, call_id),
                                    arguments_json,
                                    120.0,
                                    pal,
                                );
                            }
                            if !output_detail.is_empty() {
                                ui.label(
                                    egui::RichText::new(crate::i18n::pick(
                                        "返回结果",
                                        "Result",
                                    ))
                                    .font(ui_kit::medium_in(ui.ctx(), 11.0))
                                    .color(pal.text_weak),
                                );
                                draw_timeline_mono_box(
                                    ui,
                                    ("ai_tl_out", msg_idx, ti, call_id),
                                    output_detail,
                                    160.0,
                                    pal,
                                );
                            }
                        }
                    });
            }
            AiTimelineKind::SkillLoaded {
                call_id,
                skill_id,
                skill_name,
                description,
                instructions_preview,
                duration_ms,
            } => {
                egui::Frame::NONE
                    .fill(pal.info_bg)
                    .stroke(Stroke::new(1.0_f32, pal.accent_border()))
                    .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width(sub_w);
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let (hdr, resp) =
                            ui.allocate_exact_size(Vec2::new(sub_w, 22.0), Sense::click());
                        let hover_t = ui_kit::anim_bool(
                            ui.ctx(),
                            egui::Id::new(("ai_tl_skill_hdr", msg_idx, ti)),
                            resp.hovered(),
                            0.10,
                        );
                        if hover_t > 0.01 {
                            ui.painter().rect_filled(
                                hdr,
                                4.0,
                                ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t),
                            );
                        }
                        ui_icons::draw(
                            ui.painter(),
                            Rect::from_center_size(
                                egui::pos2(hdr.left() + 8.0, hdr.center().y),
                                Vec2::splat(12.0),
                            ),
                            Icon::FnBook,
                            pal.brand_ink(),
                        );
                        let dur_txt = format_timeline_duration_ms(*duration_ms);
                        let dur_font = FontId::monospace(10.0);
                        let dur_galley = ui.painter().layout_no_wrap(
                            dur_txt,
                            dur_font,
                            pal.text_muted,
                        );
                        let dur_sz = dur_galley.size();
                        let dur_w = dur_sz.x + 8.0;
                        ui.painter().galley(
                            egui::pos2(hdr.right() - 16.0 - dur_sz.x, hdr.center().y - dur_sz.y * 0.5),
                            dur_galley,
                            pal.text_muted,
                        );
                        let caret_pos = egui::pos2(hdr.right() - 7.0, hdr.center().y);
                        if entry.expanded {
                            ui_kit::caret(ui, caret_pos, pal.brand_ink());
                        } else {
                            ui_kit::caret_right(ui, caret_pos, pal.brand_ink());
                        }
                        let title = if crate::i18n::is_en() {
                            format!("Loaded Skill · {skill_name}")
                        } else {
                            format!("已加载技能 · {skill_name}")
                        };
                        let hdr_font = ui_kit::medium_in(ui.ctx(), 12.0);
                        let skill_galley = layout_singleline_truncated(
                            ui.painter(),
                            &title,
                            hdr_font,
                            pal.brand_ink(),
                            (sub_w - 22.0 - dur_w - 18.0).max(40.0),
                        );
                        let clipped = skill_galley.elided;
                        let skill_h = skill_galley.size().y;
                        ui.painter().galley(
                            egui::pos2(hdr.left() + 20.0, hdr.center().y - skill_h * 0.5),
                            skill_galley,
                            pal.brand_ink(),
                        );
                        if resp.hovered() {
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        if resp.clicked() {
                            toggled = Some(ti);
                        }
                        if clipped {
                            resp.on_hover_text(&title);
                        }
                        if entry.expanded {
                            let (div, _) =
                                ui.allocate_exact_size(Vec2::new(sub_w, 1.0), Sense::hover());
                            ui.painter()
                                .rect_filled(div, 0.0, pal.chrome_separator());
                            ui.horizontal_wrapped(|ui| {
                                ui.spacing_mut().item_spacing = Vec2::new(6.0, 2.0);
                                ui.label(
                                    egui::RichText::new(skill_id)
                                        .font(FontId::monospace(11.0))
                                        .color(pal.text_weak),
                                );
                                ui.label(
                                    egui::RichText::new(format!("耗时 {duration_ms} ms"))
                                        .size(11.0)
                                        .color(pal.text_muted),
                                );
                            });
                            if !description.trim().is_empty() {
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(description)
                                            .size(12.0)
                                            .color(pal.text),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                            }
                            if !instructions_preview.trim().is_empty() {
                                draw_timeline_mono_box(
                                    ui,
                                    ("ai_tl_skill_prev", msg_idx, ti, call_id),
                                    instructions_preview,
                                    130.0,
                                    pal,
                                );
                            }
                        }
                    });
            }
            AiTimelineKind::Steer {
                text, attachments, ..
            } => {
                draw_ai_steer_card(
                    ui,
                    inner_card_w,
                    pal,
                    crate::i18n::pick("插话纠偏", "Steer"),
                    text,
                    attachments,
                );
            }
            AiTimelineKind::ApprovalDenied {
                tool_name, reason, ..
            } => {
                let deny_resp = egui::Frame::NONE
                    .fill(pal.warn_bg)
                    .stroke(Stroke::new(1.0_f32, pal.warn_border()))
                    .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                    .inner_margin(egui::Margin {
                        left: 11,
                        right: 8,
                        top: 5,
                        bottom: 5,
                    })
                    .show(ui, |ui| {
                        ui.set_width((inner_card_w - 21.0).max(60.0));
                        ui.spacing_mut().item_spacing.y = 3.0;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 5.0;
                            let (ir, _) =
                                ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                            paint_tiny_warn_triangle(ui.painter(), ir.center(), pal.warn_fg);
                            ui.label(
                                egui::RichText::new(format!("审批已拒绝 · {tool_name}"))
                                    .font(ui_kit::medium_in(ui.ctx(), 12.0))
                                    .color(pal.warn_fg),
                            );
                        });
                        if !reason.trim().is_empty() {
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(format!("原因：{reason}"))
                                        .size(12.0)
                                        .color(pal.text),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        }
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(crate::i18n::pick(
                                    "已将拒绝原因反馈给 AI，继续调整方案",
                                    "Denial feedback sent to agent; continuing turn",
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            )
                            .wrap(),
                        );
                    });
                let r = deny_resp.response.rect;
                ui.painter().rect_filled(
                    Rect::from_min_max(
                        egui::pos2(r.left() + 1.0, r.top() + 4.0),
                        egui::pos2(r.left() + 4.0, r.bottom() - 4.0),
                    ),
                    1.5,
                    pal.warn_fg,
                );
            }
            AiTimelineKind::Compacted {
                mode_label,
                before_items,
                after_items,
                before_tokens,
                after_tokens,
                summary_preview,
            } => {
                let has_preview = summary_preview
                    .as_deref()
                    .is_some_and(|s| !s.trim().is_empty());
                egui::Frame::NONE
                    .fill(pal.surface_subtle())
                    .stroke(Stroke::new(1.0_f32, pal.chrome_separator()))
                    .corner_radius(f32::from(crate::tokens::surface::PILL_R))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.set_width(sub_w);
                        ui.spacing_mut().item_spacing.y = 4.0;
                        let sense = if has_preview {
                            Sense::click()
                        } else {
                            Sense::hover()
                        };
                        let (hdr, resp) = ui.allocate_exact_size(Vec2::new(sub_w, 20.0), sense);
                        if has_preview && resp.hovered() {
                            ui.painter().rect_filled(hdr, 4.0, pal.hover);
                            ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
                        }
                        ui_icons::draw(
                            ui.painter(),
                            Rect::from_center_size(
                                egui::pos2(hdr.left() + 8.0, hdr.center().y),
                                Vec2::splat(12.0),
                            ),
                            Icon::Consolidate,
                            pal.text_weak,
                        );
                        let lbl = format!(
                            "上下文已压缩 · {mode_label} · {before_items}→{after_items} 条 · {before_tokens}→{after_tokens} tokens"
                        );
                        let font = FontId::proportional(11.0);
                        let compact_galley = layout_singleline_truncated(
                            ui.painter(),
                            &lbl,
                            font,
                            pal.text_weak,
                            (sub_w - if has_preview { 34.0 } else { 22.0 }).max(40.0),
                        );
                        let clipped = compact_galley.elided;
                        let compact_h = compact_galley.size().y;
                        ui.painter().galley(
                            egui::pos2(hdr.left() + 20.0, hdr.center().y - compact_h * 0.5),
                            compact_galley,
                            pal.text_weak,
                        );
                        if has_preview {
                            let caret_pos = egui::pos2(hdr.right() - 7.0, hdr.center().y);
                            if entry.expanded {
                                ui_kit::caret(ui, caret_pos, pal.text_weak);
                            } else {
                                ui_kit::caret_right(ui, caret_pos, pal.text_weak);
                            }
                            if resp.clicked() {
                                toggled = Some(ti);
                            }
                        }
                        if clipped {
                            resp.on_hover_text(&lbl);
                        }
                        if entry.expanded
                            && let Some(preview) = summary_preview.as_deref()
                            && !preview.trim().is_empty()
                        {
                            let (div, _) =
                                ui.allocate_exact_size(Vec2::new(sub_w, 1.0), Sense::hover());
                            ui.painter()
                                .rect_filled(div, 0.0, pal.chrome_separator());
                            draw_timeline_mono_box(
                                ui,
                                ("ai_tl_compact_prev", msg_idx, ti),
                                preview,
                                120.0,
                                pal,
                            );
                        }
                    });
            }
            AiTimelineKind::AssistantNote { text, .. } => {
                if !text.trim().is_empty() {
                    egui::Frame::NONE
                        .inner_margin(egui::Margin {
                            left: 2,
                            right: 2,
                            top: 2,
                            bottom: 2,
                        })
                        .show(ui, |ui| {
                            ui.set_width((inner_card_w - 6.0).max(60.0));
                            render_streaming_text_blocks(ui, text.as_str(), 12.0, pal.text);
                        });
                }
            }
        }
    }
    toggled
}

fn draw_ai_steer_card(
    ui: &mut egui::Ui,
    inner_card_w: f32,
    pal: crate::theme::ThemePalette,
    header_label: &str,
    text: &str,
    attachments: &[String],
) {
    let st_resp = egui::Frame::NONE
        .fill(pal.accent_tint)
        .stroke(Stroke::new(1.0_f32, pal.accent_border()))
        .corner_radius(f32::from(crate::tokens::surface::PILL_R))
        .inner_margin(egui::Margin {
            left: 11,
            right: 8,
            top: 5,
            bottom: 5,
        })
        .show(ui, |ui| {
            ui.set_width((inner_card_w - 21.0).max(60.0));
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let (ir, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                ui_icons::draw(ui.painter(), ir, Icon::CommentNext, pal.brand_ink());
                ui.label(
                    egui::RichText::new(header_label)
                        .font(ui_kit::medium_in(ui.ctx(), 11.0))
                        .color(pal.brand_ink()),
                );
            });
            ui.add(
                egui::Label::new(egui::RichText::new(text).size(12.0).color(pal.text))
                    .selectable(true)
                    .wrap(),
            );
            if !attachments.is_empty() {
                let att_txt = if crate::i18n::is_en() {
                    format!("Attached: {}", attachments.join(", "))
                } else {
                    format!("附带：{}", attachments.join("、"))
                };
                ui.add(
                    egui::Label::new(egui::RichText::new(att_txt).size(11.0).color(pal.text_weak))
                        .wrap(),
                );
            }
        });
    let r = st_resp.response.rect;
    ui.painter().rect_filled(
        Rect::from_min_max(
            egui::pos2(r.left() + 1.0, r.top() + 4.0),
            egui::pos2(r.left() + 4.0, r.bottom() - 4.0),
        ),
        1.5,
        pal.accent,
    );
}

fn draw_ai_tool_step(
    ui: &mut egui::Ui,
    step_id: egui::Id,
    log: &str,
) {
    let pal = crate::theme::palette();
    let (icon, is_err) = classify_tool_log(log);
    let (rect, resp) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), 22.0), Sense::hover());
    let row_rect = Rect::from_min_max(
        egui::pos2(rect.left() + 14.0, rect.top()),
        rect.right_bottom(),
    );
    let hover_t = ui_kit::anim_bool(ui.ctx(), step_id.with("h"), resp.hovered(), 0.10);
    if hover_t > 0.01 {
        ui.painter().rect_filled(
            row_rect,
            4.0,
            ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, hover_t),
        );
    }
    let fg = if is_err { pal.err_fg } else { pal.text };
    let icon_fg = if is_err { pal.err_fg } else { pal.text_weak };
    let ir = Rect::from_center_size(
        egui::pos2(row_rect.left() + 10.0, row_rect.center().y),
        Vec2::splat(13.0),
    );
    ui_icons::draw_excel(ui.painter(), ir, icon, icon_fg, true);

    let max_txt_w = (row_rect.width() - 38.0).max(32.0);
    let log_g = layout_singleline_truncated(
        ui.painter(),
        log,
        FontId::proportional(12.0),
        fg,
        max_txt_w,
    );
    let clipped = log_g.elided;
    let log_pos = Align2::LEFT_CENTER
        .anchor_size(
            egui::pos2(row_rect.left() + 21.0, row_rect.center().y),
            log_g.size(),
        )
        .min;
    ui.painter().galley(log_pos, log_g, fg);

    let mc = egui::pos2(row_rect.right() - 8.0, row_rect.center().y);
    if is_err {
        ui_icons::draw_mono(
            ui.painter(),
            Rect::from_center_size(mc, Vec2::splat(12.0)),
            Icon::InvalidCircle,
            pal.err_fg,
        );
    } else {
        paint_tiny_check(ui.painter(), mc, pal.accent);
    }
    if clipped {
        resp.on_hover_text(log);
    }
}

#[cfg(test)]
mod grouped_undo_tests {
    use super::*;
    use std::path::PathBuf;

    fn edited_by_ai() -> Box<SheetApp> {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant, content: String::new(), reasoning: String::new(),
            reasoning_open: false, tool_logs: Vec::new(), timeline: Vec::new(), error: None, undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let tool = ToolCallSpec { name: "set_cells".into(), arguments: json!({
            "edits": [{"cell":"A1", "value":100}]
        }) };
        let AiToolOutput::Ready(_, result) = app.execute_ai_tool(&tool, &ctx) else { panic!("expected immediate result") };
        assert_eq!(result["ok"], true);
        app
    }

    fn manual_edit(app: &mut SheetApp, col: u32) {
        app.sel = (0, col);
        app.sel_end = app.sel;
        app.begin_edit(Some("200".into()));
        assert!(app.commit_edit(None));
    }

    #[test]
    fn ai_lerp_color_fades_transparent_without_overbrightening() {
        let pal = crate::theme::palette_for(crate::theme::AppTheme::Light);
        let mid = ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, 0.5);
        assert!(
            mid.r() <= mid.a() && mid.g() <= mid.a() && mid.b() <= mid.a(),
            "ui_kit::lerp_color must emit gamma-premultiplied color, got {mid:?}"
        );
        let comp = pal.card_bg.blend(mid);
        let lo = pal.hover.r().min(pal.card_bg.r()).saturating_sub(1);
        let hi = pal.hover.r().max(pal.card_bg.r()).saturating_add(1);
        assert!(
            (lo..=hi).contains(&comp.r()),
            "composited AI hover fade {comp:?} escaped [{lo}, {hi}]"
        );
    }

    #[test]
    fn ai_aurora_shimmer_bar_samples_spectrum_and_is_static_in_high_contrast() {
        // Spectrum samples Indigo -> Sky -> Emerald smoothly
        let light_start = aurora_spectrum_color(0.0, false);
        let light_mid = aurora_spectrum_color(1.0 / 3.0, false);
        let light_end = aurora_spectrum_color(2.0 / 3.0, false);
        assert_eq!(light_start, Color32::from_rgb(99, 102, 241));
        assert_eq!(light_mid, Color32::from_rgb(14, 165, 233));
        assert_eq!(light_end, Color32::from_rgb(16, 185, 129));

        let ctx = egui::Context::default();
        let rect = Rect::from_min_size(egui::pos2(0.0, 40.0), Vec2::new(340.0, 2.5));
        for theme in crate::theme::AppTheme::ALL {
            let pal = crate::theme::palette_for(theme);
            let out = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    paint_ai_aurora_shimmer_bar(ui.painter(), rect, pal, 1.25);
                });
            });
            if theme == crate::theme::AppTheme::HighContrast {
                assert!(
                    out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Rect(r) if r.fill == pal.accent && r.rect == rect)),
                    "HighContrast must emit static solid accent bar"
                );
            } else {
                assert!(
                    out.shapes.iter().any(|s| matches!(&s.shape, egui::Shape::Mesh(m) if m.vertices.len() > 4)),
                    "{theme:?} must emit smooth aurora gradient mesh"
                );
            }
        }
    }

    #[test]
    fn disk_reload_blocks_ai_prompt_and_undo_only_until_workbook_is_editable() {
        let _env = crate::test_env::TestEnv::new("reload_ai_undo");
        let mut app = edited_by_ai();
        let depth = app.undo.depth();
        let (_tx, rx) = std::sync::mpsc::channel();
        app.tasks.open_rx = Some(rx);
        app.tasks.open_label = Some("reload.xlsx".into());
        app.tasks.busy = true;
        app.start_ai_prompt("检查合计".into());
        assert_eq!(app.ai.draft, "检查合计");
        assert!(!app.ai.busy && app.ai.runtime_session.is_none());
        app.undo_last_ai_change();
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(100.0));
        app.tasks.busy = false;
        app.tasks.open_label = None;
        app.undo_last_ai_change();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);

        app.tasks.open_rx = None;
        app.recalc_all_async();
        assert!(app.tasks.busy && app.tasks.open_rx.is_some());
        assert!(app.check_ai_workbook_ready().is_ok(), "F9 keeps the same workbook");
    }

    #[test]
    fn ai_undo_preserves_subsequent_manual_edit_and_redo_order() {
        let _env = crate::test_env::TestEnv::new("ai_undo_preserve");
        let mut app = edited_by_ai();
        manual_edit(&mut app, 1);
        app.undo_last_ai_change();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(200.0));
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
        app.do_undo(true);
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(100.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(200.0));
    }

    #[test]
    fn ai_undo_refuses_overlapping_manual_edit_and_other_workbook() {
        let _env = crate::test_env::TestEnv::new("ai_undo_refuse");
        let mut app = edited_by_ai();
        manual_edit(&mut app, 0);
        let depth = app.undo.depth();
        app.undo_last_ai_change();
        assert_eq!(app.undo.depth(), depth);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(200.0));
        app.open_in_new_tab(PathBuf::new());
        manual_edit(&mut app, 0);
        app.undo_last_ai_change();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(200.0));
    }

    #[test]
    fn ai_set_cells_supports_inline_colors_bold_and_sheet_dimensions_reporting() {
        let _env = crate::test_env::TestEnv::new("ai_inline_styles_dims");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.wb.sheet_mut(0).cols.set(1, 36.0);
        app.wb.sheet_mut(0).rows.set(1, 30.0);

        let overview = build_workbook_context(&app, 0, (0, 0, 1, 1));
        assert!(overview.contains("默认列宽") && overview.contains("默认行高"), "{overview}");

        let inspect = ToolCallSpec {
            name: "inspect_sheet".into(),
            arguments: json!({"range": "A1:B2"}),
        };
        let AiToolOutput::Ready(_, meta) = app.execute_ai_tool(&inspect, &ctx) else {
            panic!("expected immediate inspect_sheet");
        };
        assert_eq!(meta["default_col_width_px"], 72);
        assert_eq!(meta["default_row_height_px"], 18);
        assert_eq!(meta["col_widths_px"]["B"], 36);
        assert_eq!(meta["row_heights_px"]["2"], 30);

        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let write = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({
                "edits": [
                    {"cell": "A1", "value": 1, "fill_hex": "#1B3581", "font_hex": "#FFFFFF", "bold": true},
                    {"cell": "B2", "fill_hex": "#09BD8D"}
                ]
            }),
        };
        let AiToolOutput::Ready(_, res) = app.execute_ai_tool(&write, &ctx) else {
            panic!("expected immediate set_cells");
        };
        assert_eq!(res["ok"], true);
        let st_a1 = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).clone();
        let st_b2 = app.wb.styles.get(app.wb.sheet(0).style_of(1, 1)).clone();
        assert_eq!(st_a1.fill, Some([0x1B, 0x35, 0x81]));
        assert_eq!(st_a1.color, [0xFF, 0xFF, 0xFF]);
        assert!(st_a1.bold);
        assert_eq!(st_b2.fill, Some([0x09, 0xBD, 0x8D]));

        app.undo_last_ai_change();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).fill, None);
        assert_eq!(app.wb.styles.get(app.wb.sheet(0).style_of(1, 1)).fill, None);
    }

    #[test]
    fn ai_floating_card_panel_renders_tool_steps_error_and_action_capsules() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_floating_card_ui");
        let mut app = edited_by_ai();
        app.ai.open = true;
        app.ai.messages.insert(
            0,
            AiMessage {
                role: AiRole::User,
                content: "随机输入数字，形成一幅像素画".into(),
                reasoning: String::new(),
                reasoning_open: false,
                tool_logs: Vec::new(),
                timeline: Vec::new(),
                error: None,
                undo_ids: Vec::new(),
                exported_files: Vec::new(),
            },
        );
        if let Some(last) = app.ai.messages.last_mut() {
            last.reasoning = "先检查列宽与行高比例".into();
            last.tool_logs = vec![
                "读取工作簿概览".into(),
                "查看 Sheet1!A1:P20（1 项）".into(),
                "写入 16 个单元格".into(),
                "设置样式 A1:D4".into(),
            ];
            last.content = "已完成像素画绘制。".into();
            last.error = Some("示例提示横幅".into());
        }

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        let out = ctx.run(raw, |ctx| app.draw_ai_panel(ctx));

        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("AI 助手"), "{joined}");
        assert!(joined.contains("已完成 4 项表格操作"), "{joined}");
        assert!(joined.contains("复制"), "{joined}");
        assert!(joined.contains("撤销本轮表格编辑"), "{joined}");
    }

    #[test]
    fn ai_demo_env_hook_populates_markdown_and_renders_without_width_drift() {
        let env = crate::test_env::TestEnv::new("ai_demo_hook");
        env.sc("SC_AI_DEMO", "1");
        env.sc("SC_SHOT", "1");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        assert!(app.ai.open, "SC_AI_DEMO=1 应自动打开 AI 面板");
        assert_eq!(app.ai.messages.len(), 2);

        // 模拟 1440x900 主窗口扣除标题栏+功能区+编辑栏(~182px)与状态栏(~26px)后的 AI 面板实际高度 692px
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 692.0),
            )),
            ..Default::default()
        };
        let mut baseline = None;
        let mut last_out = None;
        for _ in 0..4 {
            let out = ctx.run(raw.clone(), |ctx| {
                app.draw_ai_panel(ctx);
                let w = 1440.0 - ctx.available_rect().right();
                let exp = *baseline.get_or_insert(w);
                assert!((w - exp).abs() < 0.01, "demo panel width crept: {exp} -> {w}");
            });
            assert!(!out.shapes.is_empty());
            last_out = Some(out);
        }

        // 检查：1) 滚动区严格裁切于输入盒上方；2) 多行用户气泡内文本左对齐；3) 表格/引用/微操作全部落于视口内
        fn walk_texts(
            clip: egui::Rect,
            s: &egui::Shape,
            out: &mut Vec<(String, egui::Pos2, egui::Rect, egui::Rect, Vec<egui::Rect>)>,
        ) {
            match s {
                egui::Shape::Text(ts) => {
                    let vis = ts.visual_bounding_rect();
                    let row_rects: Vec<egui::Rect> = ts
                        .galley
                        .rows
                        .iter()
                        .map(|r| r.rect.translate(ts.pos.to_vec2()))
                        .collect();
                    out.push((ts.galley.text().to_owned(), ts.pos, vis, clip, row_rects));
                }
                egui::Shape::Vec(v) => {
                    for x in v {
                        walk_texts(clip, x, out);
                    }
                }
                _ => {}
            }
        }
        let out = last_out.unwrap();
        let mut items = Vec::new();
        for cs in &out.shapes {
            walk_texts(cs.clip_rect, &cs.shape, &mut items);
        }

        let send_top = items
            .iter()
            .find(|(t, ..)| t == "发送")
            .map(|(_, _, vis, ..)| vis.top())
            .expect("composer 发送 button should render");
        // 输入盒顶部位于发送按钮上方约 48px；聊天区裁切底边应位于输入盒之上（留出 >= 8px 清晰留白）
        let composer_box_top = send_top - 48.0;

        for needle in [
            "请汇总各部门",
            "Q1 部门营收与毛利率汇总",
            "=IF(C2=0, 0, (C2-D2)/C2)",
            "华东区",
            "西北区",
            "达标",
            "需复核",
            "已写入动态公式",
            "撤销本轮表格编辑",
        ] {
            let hit = items
                .iter()
                .find(|(t, ..)| t.contains(needle))
                .unwrap_or_else(|| panic!("demo viewport missing expected text `{needle}`"));
            let (_, _, vis, clip, _) = hit;
            assert!(
                clip.max.y <= composer_box_top,
                "chat item `{needle}` clip_rect.max.y={} bleeds into composer (composer_box_top={})",
                clip.max.y,
                composer_box_top
            );
            assert!(
                vis.bottom() <= clip.max.y + 1.0,
                "demo item `{needle}` pushed off-screen: bottom={} > clip.max.y={}",
                vis.bottom(),
                clip.max.y
            );
        }

        let user_hit = items
            .iter()
            .find(|(t, ..)| t.contains("请汇总各部门"))
            .expect("user bubble text");
        assert!(
            user_hit.4.len() >= 2,
            "expected multi-line user bubble in demo, got {} row(s)",
            user_hit.4.len()
        );
        assert!(
            (user_hit.4[1].min.x - user_hit.4[0].min.x).abs() <= 1.0,
            "multi-line user bubble line 2 must be left-aligned: row0={:?}, row1={:?}",
            user_hit.4[0],
            user_hit.4[1]
        );
        // 气泡整体靠右放置（x 起点大于面板中线偏左，至少高于 panel left + 25px）
        let panel_left = 1440.0 - baseline.unwrap();
        assert!(
            user_hit.2.left() > panel_left + 32.0,
            "user bubble should stay right-aligned in feed: text_left={}, panel_left={}",
            user_hit.2.left(),
            panel_left
        );
        drop(env);
    }

    #[test]
    fn ai_demo_150dpi_1440x900_collapses_completed_tools_and_shows_answer_heading_above_fold() {
        let env = crate::test_env::TestEnv::new("ai_demo_150dpi_fold");
        env.sc("SC_AI_DEMO", "1");
        env.sc("SC_SHOT", "1");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        assert!(app.ai.open);
        let first_step_summary = "读取工作簿概览";

        // 1440x900 物理窗口 @ 150% DPI = 960x600 逻辑像素；扣除顶栏+功能区+编辑栏+底栏(~196pt)后，AI 面板约 404pt 高
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(960.0, 404.0),
            )),
            ..Default::default()
        };
        let mut last_out = None;
        for _ in 0..3 {
            last_out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
        }
        let out = last_out.unwrap();

        fn walk_texts(
            clip: egui::Rect,
            s: &egui::Shape,
            out: &mut Vec<(String, egui::Rect, egui::Rect)>,
        ) {
            match s {
                egui::Shape::Text(ts) => {
                    out.push((ts.galley.text().to_owned(), ts.visual_bounding_rect(), clip));
                }
                egui::Shape::Vec(v) => {
                    for x in v {
                        walk_texts(clip, x, out);
                    }
                }
                _ => {}
            }
        }
        let mut items = Vec::new();
        for cs in &out.shapes {
            walk_texts(cs.clip_rect, &cs.shape, &mut items);
        }

        // 1) 已完成的工具记录默认收成一行，不展开各步明细
        assert!(
            items.iter().any(|(t, ..)| t.contains("已完成 3 项表格操作")),
            "collapsed tool summary row should be visible"
        );
        assert!(
            !items.iter().any(|(t, ..)| t.contains(&first_step_summary)),
            "completed tool step `{first_step_summary}` should be collapsed by default"
        );

        // 2) 回答标题与首段要点直接落在 150% 首屏（输入盒裁切线之上）
        let send_top = items
            .iter()
            .find(|(t, ..)| t == "发送")
            .map(|(_, vis, _)| vis.top())
            .expect("composer 发送 button should render");
        let composer_box_top = send_top - 48.0;
        let heading = items
            .iter()
            .find(|(t, ..)| t.contains("Q1 部门营收与毛利率汇总"))
            .expect("answer heading should render on first screen at 150% DPI");
        assert!(
            heading.1.bottom() <= heading.2.max.y.min(composer_box_top) + 1.0,
            "answer heading pushed below fold at 150% DPI: bottom={}, clip_max_y={}, composer_top={}",
            heading.1.bottom(),
            heading.2.max.y,
            composer_box_top
        );
        drop(env);
    }

    #[test]
    fn completed_action_summary_expands_to_structured_timeline_and_collapses_again() {
        let env = crate::test_env::TestEnv::new("ai_timeline_summary");
        env.sc("SC_AI_DEMO", "1");
        env.sc("SC_SHOT", "1");
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1440.0, 900.0))),
            ..Default::default()
        };
        fn find(shape: &egui::Shape, text: &str) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::Text(t) if t.galley.text().contains(text) => {
                    Some(t.visual_bounding_rect().center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| find(s, text)),
                _ => None,
            }
        }
        for open in [false, true, false] {
            let _ = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
            let out = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
            let locate = |text| out.shapes.iter().find_map(|s| find(&s.shape, text));
            assert_eq!(locate("读取工作簿概览").is_some(), open);
            assert_eq!(locate("思考过程 · 第 1 轮").is_some(), open);
            assert!(locate("Q1 部门营收与毛利率汇总").is_some());
            let pos = locate("已完成 3 项表格操作").expect("summary must stay clickable");
            for pressed in [true, false] {
                let mut click = raw.clone();
                click.events = vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos, button: egui::PointerButton::Primary, pressed, modifiers: egui::Modifiers::NONE,
                    },
                ];
                let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
            }
        }
    }

    #[test]
    fn ai_panel_width_stays_stable_without_creep_across_frames() {
        let _env = crate::test_env::TestEnv::new("ai_panel_width_no_creep");
        let mut app = edited_by_ai();
        app.ai.open = true;
        app.ai.request_input_focus = true;

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };

        let mut baseline_width: Option<f32> = None;
        for frame in 0..30 {
            if frame == 8 {
                app.ai.settings_open = true;
            } else if frame == 14 {
                app.ai.settings_open = false;
                app.ai.confirmation_label = Some("即将覆盖 Sheet1!A1:D20 中的已有数据".into());
            } else if frame == 20 {
                app.ai.confirmation_label = None;
                if let Some(last) = app.ai.messages.last_mut() {
                    last.reasoning = "检查数据区域与公式依赖".into();
                    last.reasoning_open = true;
                    last.tool_logs = vec!["读取工作簿概览".into(), "填充公式 C2:C100".into()];
                    last.content = "已完成汇总。".into();
                }
            }
            let _ = ctx.run(raw.clone(), |ctx| {
                app.draw_ai_panel(ctx);
                let panel_w = 1440.0 - ctx.available_rect().right();
                let expected = *baseline_width.get_or_insert(panel_w);
                assert!(
                    (panel_w - expected).abs() < 0.01,
                    "AI panel width drifted on frame {frame}: baseline={expected}, got={panel_w}"
                );
                assert!(
                    (panel_w - 376.0).abs() <= 10.0,
                    "unexpected initial AI panel width on frame {frame}: {panel_w}"
                );
            });
        }
    }

    #[test]
    fn ai_endpoint_ipv6_query_json_string_preservation_and_style_validation() {
        // 1) IPv6 + query + fragment URL parsing
        let ep = parse_endpoint("http://[::1]:8080/v1/?api-version=2024#frag").unwrap();
        assert!(!ep.https);
        assert_eq!(ep.host, "::1");
        assert_eq!(ep.port, 8080);
        assert_eq!(ep.base_path, "/v1/chat/completions?api-version=2024");

        // 2) JSON strings write verbatim text (preserving leading zeros), numbers write numbers
        assert_eq!(json_to_cell_value(&json!("00123")), Value::Text("00123".into()));
        assert_eq!(json_to_cell_value(&json!("")), Value::Empty);
        assert_eq!(json_to_cell_value(&json!(123)), Value::Number(123.0));

        // 3) tool_style_range rejects invalid hex colors and axis-wide outer borders
        let mut app = SheetApp::new_with_context(&egui::Context::default(), None);
        let (_, bad_hex) = app.tool_style_range(&json!({"range": "A1:B2", "fill_hex": "not-a-color"}));
        assert_eq!(bad_hex["ok"], false);
        let (_, bad_outer) = app.tool_style_range(&json!({"range": "A:A", "borders": "outer"}));
        assert_eq!(bad_outer["ok"], false);
    }

    #[test]
    fn ai_sandbox_mounts_are_session_scoped_and_never_leak_host_paths_to_llm() {
        let env = crate::test_env::TestEnv::new("ai_sandbox_mount_lifecycle");
        let dir_a = env.path("secret_folder_alpha");
        let dir_b = env.path("secret_folder_beta");
        let dir_out = env.path("secret_export_dir");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::create_dir_all(&dir_out).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.add_sandbox_mount(app.doc_uid, dir_a.clone());
        app.ai.add_sandbox_mount(app.doc_uid, dir_a.clone()); // dedup
        app.ai.add_sandbox_mount(app.doc_uid, dir_b.clone());
        app.ai.set_sandbox_output_dir(app.doc_uid, Some(dir_out.clone()));
        assert_eq!(app.ai.sandbox_mounts.len(), 2);
        assert!(app.ai.sandbox_output_dir.is_some());

        // LLM system context only mentions virtual paths, NEVER host paths or host folder names
        let prompt_ctx = app.ai.sandbox_context_prompt();
        assert!(prompt_ctx.contains("/input"), "{prompt_ctx}");
        assert!(prompt_ctx.contains("/input_2"), "{prompt_ctx}");
        assert!(prompt_ctx.contains("/output"), "{prompt_ctx}");
        for leaked in [
            dir_a.to_string_lossy().as_ref(),
            dir_b.to_string_lossy().as_ref(),
            dir_out.to_string_lossy().as_ref(),
            "secret_folder_alpha",
            "secret_folder_beta",
            "secret_export_dir",
        ] {
            assert!(
                !prompt_ctx.contains(leaked),
                "sandbox_context_prompt leaked `{leaked}`: {prompt_ctx}"
            );
        }

        // Switching workbook clears session mounts automatically
        app.open_in_new_tab(PathBuf::new());
        assert!(app.ai.sandbox_mounts.is_empty());
        assert!(app.ai.sandbox_output_dir.is_none());

        // Re-mount and clear via 「新对话」 (`clear_conversation`)
        app.ai.add_sandbox_mount(app.doc_uid, dir_a);
        app.ai.set_sandbox_output_dir(app.doc_uid, Some(dir_out));
        assert_eq!(app.ai.sandbox_mounts.len(), 1);
        app.ai.clear_conversation();
        assert!(app.ai.sandbox_mounts.is_empty());
        assert!(app.ai.sandbox_output_dir.is_none());
    }

    #[test]
    fn ai_run_python_always_requires_confirmation_and_renders_collapsible_code_card() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let env = crate::test_env::TestEnv::new("ai_run_python_confirm_ui");
        let photos = env.path("商品照片");
        let export_dir = env.path("导出目录");
        std::fs::create_dir_all(&photos).unwrap();
        std::fs::create_dir_all(&export_dir).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.cfg.confirm_blank_writes = false; // Even with blank-write auto-confirm ON, run_python MUST confirm!
        app.ai.add_sandbox_mount(app.doc_uid, photos.clone());
        app.ai.set_sandbox_output_dir(app.doc_uid, Some(export_dir.clone()));

        let mut call = ToolCallSpec {
            name: "run_python".into(),
            arguments: json!({
                "summary": "统计已挂载目录中的图片并写入商品明细表",
                "code": "wb_set_cell(1, 1, 'SKU')\nwb_set_cell(2, 1, 'SKU-001')\n"
            }),
        };
        let staged = app.stage_ai_confirmation(&mut call).unwrap();
        assert_eq!(
            staged.as_deref(),
            Some("统计已挂载目录中的图片并写入商品明细表")
        );

        app.ai.confirmation_label = staged.clone();
        app.ai.pending_python = Some(PendingPythonConfirm {
            summary: staged.unwrap(),
            code: call.arguments["code"].as_str().unwrap().to_owned(),
            code_open: true,
        });

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let mut baseline_w = None;
        let mut last_out = None;
        for _ in 0..3 {
            let out = ctx.run(raw.clone(), |ctx| {
                app.draw_ai_panel(ctx);
                let w = 1440.0 - ctx.available_rect().right();
                let exp = *baseline_w.get_or_insert(w);
                assert!((w - exp).abs() < 0.01, "panel width crept: {exp} -> {w}");
            });
            last_out = Some(out);
        }
        let mut texts = Vec::new();
        for cs in &last_out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("确认执行 Python 脚本"), "{joined}");
        assert!(joined.contains("统计已挂载目录中的图片并写入商品明细表"), "{joined}");
        assert!(joined.contains("wb_set_cell(1, 1, 'SKU')"), "{joined}");
        assert!(
            !joined.contains("挂载只读文件夹") && !joined.contains("输出目录(仅新建)"),
            "legacy sandbox jargon buttons must stay hidden from composer: {joined}"
        );
        assert!(joined.contains("商品照片"), "{joined}");
        assert!(joined.contains("导出目录"), "{joined}");
        assert!(joined.contains("手动") && joined.contains("自动") && joined.contains("跳过确认"), "{joined}");
        assert!(
            !joined.contains(&photos.to_string_lossy().to_string()),
            "chip/card visible text should show display name, not full host path: {joined}"
        );

        // Collapsing code hides script body
        app.ai.pending_python.as_mut().unwrap().code_open = false;
        let out = ctx.run(raw, |ctx| app.draw_ai_panel(ctx));
        let mut collapsed_texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut collapsed_texts);
        }
        let collapsed = collapsed_texts.join("\n");
        assert!(collapsed.contains("展开审阅"), "{collapsed}");
        assert!(!collapsed.contains("wb_set_cell(1, 1, 'SKU')"), "{collapsed}");
    }

    #[test]
    fn ai_run_python_async_confirmation_commit_and_single_click_undo() {
        let _env = crate::test_env::TestEnv::new("ai_run_python_async_undo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.cfg.confirm_blank_writes = false;
        app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
        app.ai.bound_doc_uid = Some(app.doc_uid);

        let tool = ToolCallSpec {
            name: "run_python".into(),
            arguments: json!({
                "summary": "批量写入测试数据并设置行高",
                "code": "wb_set_cell(1, 1, '品名', bold=True)\nwb_set_cell(2, 1, '龙井')\nwb_set_cell(2, 2, 128.5)\nwb_set_row_height(2, 42)\n'done'\n"
            }),
        };
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let AiToolOutput::Ready(label, res) = app.execute_ai_tool(&tool, &ctx) else {
            panic!("expected Ready from execute_ai_tool");
        };
        assert_eq!(res["ok"], true, "{res}");
        assert_eq!(res["value"], "done");
        assert!(label.contains("批量写入测试数据并设置行高"), "{label}");
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("品名".into()));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("龙井".into()));
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Number(128.5));
        assert!((app.wb.sheet(0).rows.size(1) - 42.0).abs() < 0.5);
        assert!(!app.ai.messages.last().unwrap().undo_ids.is_empty());

        // Single-click AI undo reverts ALL writes + row height cleanly
        app.undo_last_ai_change();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty);
        assert!((app.wb.sheet(0).rows.size(1) - app.wb.sheet(0).rows.default_size()).abs() < 0.5);
    }

    #[test]
    fn ai_drag_drop_folder_mounts_readonly_shows_hover_and_preserves_xlsx_drop() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let env = crate::test_env::TestEnv::new("ai_dnd_folder_mount");
        let dir_a = env.path("产品照片_A");
        let dir_b = env.path("产品照片_B");
        let wb_file = env.path("report.xlsx");
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        let wb = sheetcore::Workbook::new_blank();
        sheetcore::xlsx::save(&wb_file, &wb).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.ai.open = false;
        assert!(app.ai.ai_panel_rect.is_none());

        // 1) Dropping ONLY a directory while AI panel is closed opens AI panel & mounts read-only
        let mut raw_drop = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        raw_drop.dropped_files.push(egui::DroppedFile {
            path: Some(dir_a.clone()),
            ..Default::default()
        });
        let _ = ctx.run(raw_drop, |ctx| app.open_dropped_workbooks(ctx));
        assert!(app.ai.open, "dropping only directories should open AI panel");
        assert_eq!(app.ai.sandbox_mounts, vec![dir_a.clone()]);
        assert!(
            app.ai
                .status_hint
                .contains("已附带只读文件夹：产品照片_A（不会修改原文件）"),
            "{}",
            app.ai.status_hint
        );
        assert!(app.workspace.dropped_workbooks.is_empty());
        assert!(!app.status.contains("无法作为工作簿打开"), "{}", app.status);

        // 2) Hovering a directory over open AI panel renders drop-zone hint without width creep
        let mut raw_hover = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        raw_hover.hovered_files.push(egui::HoveredFile {
            path: Some(dir_b.clone()),
            mime: String::new(),
        });
        let mut base_w = None;
        let mut hover_out = None;
        for _ in 0..3 {
            hover_out = Some(ctx.run(raw_hover.clone(), |ctx| {
                app.draw_ai_panel(ctx);
                let w = 1440.0 - ctx.available_rect().right();
                let exp = *base_w.get_or_insert(w);
                assert!((w - exp).abs() < 0.01, "hover overlay drifted panel width");
            }));
        }
        assert!(app.ai.ai_panel_rect.is_some());
        let mut texts = Vec::new();
        for cs in &hover_out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("松手将文件或文件夹附带给 AI"), "{joined}");

        // 3) Dropping a second directory mounts as /input_2
        let mut raw_drop2 = egui::RawInput::default();
        raw_drop2.dropped_files.push(egui::DroppedFile {
            path: Some(dir_b.clone()),
            ..Default::default()
        });
        let _ = ctx.run(raw_drop2, |ctx| app.open_dropped_workbooks(ctx));
        assert_eq!(app.ai.sandbox_mounts.len(), 2);
        assert!(
            app.ai.status_hint.contains("产品照片_B"),
            "{}",
            app.ai.status_hint
        );

        // 4) Dropping a regular .xlsx file still routes to workbook loader, NOT sandbox mounts
        app.chrome.dialog_modal = true; // pause open_any so we can inspect dropped_workbooks queue
        let mut raw_xlsx = egui::RawInput::default();
        raw_xlsx.dropped_files.push(egui::DroppedFile {
            path: Some(wb_file.clone()),
            ..Default::default()
        });
        let _ = ctx.run(raw_xlsx, |ctx| app.open_dropped_workbooks(ctx));
        assert_eq!(app.workspace.dropped_workbooks.front(), Some(&wb_file));
        assert_eq!(app.ai.sandbox_mounts.len(), 2);
    }

    #[test]
    fn ai_mount_quick_action_chips_scan_bounded_and_never_leak_host_names() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let env = crate::test_env::TestEnv::new("ai_mount_quick_chips");
        let img_dir = env.path("机密图片目录");
        let tbl_dir = env.path("机密报表目录");
        let out_dir = env.path("机密导出目录");
        std::fs::create_dir_all(&img_dir).unwrap();
        std::fs::create_dir_all(&tbl_dir).unwrap();
        std::fs::create_dir_all(&out_dir).unwrap();

        // Populate 80 image files to verify bounded 64-entry scan cap
        for i in 0..80 {
            std::fs::write(img_dir.join(format!("secret_img_{i:03}.PNG")), b"not-read").unwrap();
        }
        std::fs::write(tbl_dir.join("secret_sales_q1.xlsx"), b"not-read").unwrap();
        std::fs::write(tbl_dir.join("secret_sales_q2.csv"), b"not-read").unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;

        // Mount image dir -> image_count capped at 64, table_count 0
        app.ai.add_sandbox_mount(app.doc_uid, img_dir.clone());
        assert_eq!(app.ai.mount_hint_stats.image_count, MOUNT_HINT_SCAN_CAP);
        assert_eq!(app.ai.mount_hint_stats.table_count, 0);
        let actions = app.ai.sandbox_quick_actions(false);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].label, "把图片和文件名做成两列表格");

        // Mount table dir + output dir on non-empty sheet -> all 3 chips appear
        app.ai.add_sandbox_mount(app.doc_uid, tbl_dir.clone());
        app.ai.set_sandbox_output_dir(app.doc_uid, Some(out_dir.clone()));
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("部门".into()),
                formula: None,
            },
        );
        assert_eq!(app.ai.mount_hint_stats.table_count, 2);
        let actions = app.ai.sandbox_quick_actions(true);
        let labels: Vec<&str> = actions.iter().map(|a| a.label).collect();
        assert_eq!(
            labels,
            vec![
                "把图片和文件名做成两列表格",
                "合并汇总目录内所有表格",
                "按列拆分当前表并保留样式导出",
            ]
        );

        // Neither sandbox_context_prompt nor quick-action prompts ever leak host paths/names/files,
        // and user-visible display_prompt & tip never expose raw developer commands/paths.
        let ctx_prompt = app.ai.sandbox_context_prompt();
        assert!(ctx_prompt.contains("export_filtered_xlsx"), "{ctx_prompt}");
        for forbidden in [
            "机密图片目录",
            "机密报表目录",
            "机密导出目录",
            "secret_img_000",
            "secret_sales_q1",
            img_dir.to_string_lossy().as_ref(),
        ] {
            assert!(!ctx_prompt.contains(forbidden), "context leaked {forbidden}");
            for act in &actions {
                assert!(
                    !act.prompt.contains(forbidden),
                    "quick action prompt leaked {forbidden}"
                );
                assert!(
                    !act.display_prompt.contains(forbidden),
                    "quick action display_prompt leaked {forbidden}"
                );
            }
        }
        for act in &actions {
            for dev_jargon in [
                "run_python",
                "/input",
                "/output",
                "export_filtered_xlsx",
                "decimal.Decimal",
                "Decimal",
                "fit=",
            ] {
                assert!(
                    !act.display_prompt.contains(dev_jargon),
                    "user-visible display_prompt leaked `{dev_jargon}`: {}",
                    act.display_prompt
                );
                assert!(
                    !act.tip.contains(dev_jargon),
                    "quick action tooltip leaked `{dev_jargon}`: {}",
                    act.tip
                );
            }
        }

        // Render panel and verify all 3 chips appear with zero width drift
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let mut base_w = None;
        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(raw.clone(), |ctx| {
                app.draw_ai_panel(ctx);
                let w = 1440.0 - ctx.available_rect().right();
                let exp = *base_w.get_or_insert(w);
                assert!((w - exp).abs() < 0.01, "quick chips drifted panel width");
            }));
        }
        let mut texts = Vec::new();
        let mut img_chip_center = None;
        fn find_text_rect(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text.contains(needle) && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_rect(inner, needle, out),
                    _ => {}
                }
            }
        }
        for cs in &out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            find_text_rect(
                std::slice::from_ref(&cs.shape),
                "把图片和文件名做成两列表格",
                &mut img_chip_center,
            );
        }
        let joined = texts.join("\n");
        for expected in [
            "把图片和文件名做成两列表格",
            "合并汇总目录内所有表格",
            "按列拆分当前表并保留样式导出",
        ] {
            assert!(joined.contains(expected), "missing chip `{expected}` in {joined}");
        }

        // Clicking a quick-action chip triggers normal start_ai_prompt flow
        let click_pos = img_chip_center.expect("image quick-action chip should have visible rect");
        app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
        for pressed in [true, false] {
            let mut click_raw = raw.clone();
            click_raw.events = vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click_raw, |ctx| app.draw_ai_panel(ctx));
        }
        assert!(app.ai.busy, "clicking quick-action chip should launch AI turn");
        let user_msg = app
            .ai
            .messages
            .first()
            .expect("user message from quick-action chip");
        assert_eq!(user_msg.role, AiRole::User);
        assert!(
            user_msg.content.contains("把附带目录里的图片和文件名整理成两列表格"),
            "user chat bubble should show plain Chinese prompt: {}",
            user_msg.content
        );
        assert!(
            !user_msg.content.contains("run_python")
                && !user_msg.content.contains("/input")
                && !user_msg.content.contains("fit="),
            "user chat bubble must never expose raw developer commands: {}",
            user_msg.content
        );
        let wire_prompt = app
            .ai
            .runtime_last_prompt
            .as_ref()
            .and_then(|(display, wire)| wire.as_deref().or(Some(display.as_str())))
            .expect("wire prompt recorded");
        assert!(
            wire_prompt.contains("run_python") && wire_prompt.contains("/input"),
            "wire prompt sent to model should retain full technical instructions: {wire_prompt}"
        );
        app.stop_ai_generation();

        // Removing mounts updates mount_hint_stats cleanly
        app.ai.remove_sandbox_mount(0);
        assert_eq!(app.ai.mount_hint_stats.image_count, 0);
        assert_eq!(app.ai.mount_hint_stats.table_count, 2);
        app.ai.remove_sandbox_mount(0);
        assert_eq!(app.ai.mount_hint_stats, MountHintStats::default());
    }

    #[test]
    fn ai_drag_drop_files_and_images_onto_ai_panel_attaches_and_plus_menu_renders_cleanly() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let env = crate::test_env::TestEnv::new("ai_dnd_files_on_panel");
        let wb_ai = env.path("ai_sales.xlsx");
        let img_ai = env.path("ai_photo.png");
        let wb_grid = env.path("grid_book.xlsx");
        let img_grid = env.path("grid_photo.png");

        let blank = sheetcore::Workbook::new_blank();
        sheetcore::xlsx::save(&wb_ai, &blank).unwrap();
        sheetcore::xlsx::save(&wb_grid, &blank).unwrap();
        let png = {
            let img = image::RgbaImage::from_pixel(16, 16, image::Rgba([40, 120, 220, 255]));
            let mut cur = std::io::Cursor::new(Vec::new());
            img.write_to(&mut cur, image::ImageFormat::Png).unwrap();
            cur.into_inner()
        };
        std::fs::write(&img_ai, &png).unwrap();
        std::fs::write(&img_grid, &png).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.show_start = false;
        app.workspace.has_open_workbook = true;
        app.ai.open = true;

        let base_raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(base_raw.clone(), |ctx| app.draw_ai_panel(ctx));
        let panel_rect = app.ai.ai_panel_rect.expect("ai_panel_rect populated");

        // 1) Dropping .xlsx + .png directly over AI panel attaches BOTH read-only (does NOT open workbook or insert grid image)
        app.chrome.dialog_modal = true;
        let mut drop_ai = base_raw.clone();
        drop_ai.events.push(egui::Event::PointerMoved(panel_rect.center()));
        drop_ai.dropped_files.push(egui::DroppedFile {
            path: Some(wb_ai.clone()),
            ..Default::default()
        });
        drop_ai.dropped_files.push(egui::DroppedFile {
            path: Some(img_ai.clone()),
            ..Default::default()
        });
        let _ = ctx.run(drop_ai, |ctx| app.open_dropped_workbooks(ctx));
        assert_eq!(app.ai.sandbox_mounts, vec![img_ai.clone(), wb_ai.clone()]);
        assert!(app.workspace.dropped_workbooks.is_empty());
        assert!(app.workspace.dropped_images.is_empty());
        assert_eq!(app.ai.mount_hint_stats.image_count, 1);
        assert_eq!(app.ai.mount_hint_stats.table_count, 1);

        // 2) Dropping .xlsx + .png over the spreadsheet grid (left of AI panel) keeps normal workbook/image behavior
        let mut drop_grid = base_raw.clone();
        drop_grid
            .events
            .push(egui::Event::PointerMoved(egui::pos2(120.0, 200.0)));
        drop_grid.dropped_files.push(egui::DroppedFile {
            path: Some(wb_grid.clone()),
            ..Default::default()
        });
        drop_grid.dropped_files.push(egui::DroppedFile {
            path: Some(img_grid.clone()),
            ..Default::default()
        });
        let _ = ctx.run(drop_grid, |ctx| app.open_dropped_workbooks(ctx));
        assert_eq!(app.ai.sandbox_mounts.len(), 2);
        assert_eq!(app.workspace.dropped_workbooks.front(), Some(&wb_grid));
        assert_eq!(app.workspace.dropped_images.len(), 1);
        app.workspace.dropped_workbooks.clear();
        app.workspace.dropped_images.clear();
        app.chrome.dialog_modal = false;

        // 3) Opening the compact `+` popup menu renders file/folder/export options with zero width creep
        app.ai.attach_menu_open = true;
        let mut base_w = None;
        let mut last_out = None;
        for _ in 0..3 {
            last_out = Some(ctx.run(base_raw.clone(), |ctx| {
                app.draw_ai_panel(ctx);
                let w = 1440.0 - ctx.available_rect().right();
                let exp = *base_w.get_or_insert(w);
                assert!((w - exp).abs() < 0.01, "attach popup drifted panel width");
            }));
        }
        let mut texts = Vec::new();
        for cs in &last_out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("选择文件…"), "{joined}");
        assert!(joined.contains("选择文件夹…"), "{joined}");
        assert!(joined.contains("自定义导出目录…"), "{joined}");
        assert!(joined.contains("ai_sales.xlsx"), "{joined}");
        assert!(joined.contains("ai_photo.png"), "{joined}");
        assert!(!joined.contains("/files/"), "raw virtual path should not clutter chip UI: {joined}");
    }

    #[test]
    fn ai_welcome_card_ui_renders_hero_and_prompt_cards_across_themes() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        fn find_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text.contains(needle) && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_center(inner, needle, out),
                    _ => {}
                }
            }
        }

        let env = crate::test_env::TestEnv::new("ai_welcome_card_ui");
        env.sc("SC_SHOT", "1");
        let orig_theme = crate::theme::current_theme();
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.messages.clear();

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 628.0),
            )),
            ..Default::default()
        };

        let mut baseline_w = None;
        let mut first_card_pos = None;
        for &th in &crate::theme::AppTheme::ALL {
            crate::theme::set_current_theme(th);
            let mut last_out = None;
            for _ in 0..3 {
                last_out = Some(ctx.run(raw.clone(), |ctx| {
                    app.draw_ai_panel(ctx);
                    let w = 1440.0 - ctx.available_rect().right();
                    let exp = *baseline_w.get_or_insert(w);
                    assert!(
                        (w - exp).abs() < 0.01,
                        "welcome card panel width crept in {th:?}: {exp} -> {w}"
                    );
                }));
            }
            let out = last_out.unwrap();
            let mut texts = Vec::new();
            for cs in &out.shapes {
                collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
                if th == crate::theme::AppTheme::Light {
                    find_text_center(
                        std::slice::from_ref(&cs.shape),
                        "总结当前工作表的数据结构与关键指标",
                        &mut first_card_pos,
                    );
                }
            }
            let joined = texts.join("\n");
            for expected in [
                "AI 助手",
                "可分析表格数据、编写公式与整理排版",
                "快捷开始",
                "总结当前工作表的数据结构与关键指标",
                "为当前选区编写公式并自动填充计算",
                "按当前表数据新建一张分类汇总表",
                "排查并修复当前工作表中的公式错误",
            ] {
                assert!(
                    joined.contains(expected),
                    "theme {th:?} missing welcome card text `{expected}`:\n{joined}"
                );
            }
            for removed in ["AI 表格助手", "多轮工具推理", "拖入文件附带", "修改一键撤销"]
            {
                assert!(
                    !joined.contains(removed),
                    "theme {th:?} should not render removed jargon/buzzword `{removed}`:\n{joined}"
                );
            }
        }
        crate::theme::set_current_theme(orig_theme);

        // Clicking a welcome prompt card launches a user turn cleanly
        let click_pos = first_card_pos.expect("welcome prompt card should be visible");
        app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
        for pressed in [true, false] {
            let mut click_raw = raw.clone();
            click_raw.events = vec![
                egui::Event::PointerMoved(click_pos),
                egui::Event::PointerButton {
                    pos: click_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click_raw, |ctx| app.draw_ai_panel(ctx));
        }
        assert!(app.ai.busy, "clicking welcome prompt card should launch AI turn");
        assert!(
            app.ai
                .messages
                .first()
                .is_some_and(|m| m.role == AiRole::User && m.content.contains("总结当前工作表")),
            "expected prompt message after clicking card: {:?}",
            app.ai.messages
        );
        app.stop_ai_generation();
    }

    #[test]
    fn ai_ui_polish_origin_diff_sanitizer_and_high_risk_detection() {
        // 1) URL origin comparison ignores path & trailing slash changes, detects host/port/scheme changes
        let o1 = url_origin("https://deepseek.hollantex.net/v1");
        let o2 = url_origin("https://deepseek.hollantex.net/v1/");
        let o3 = url_origin("https://DEEPSEEK.HOLLANTEX.NET/v2/chat");
        let o4 = url_origin("https://api.openai.com/v1");
        let o5 = url_origin("http://deepseek.hollantex.net/v1");
        assert!(o1.is_some());
        assert_eq!(o1, o2);
        assert_eq!(o1, o3);
        assert_ne!(o1, o4);
        assert_ne!(o1, o5);

        // 2) Diff preview cell sanitizer folds newlines into single line and truncates cleanly
        assert_eq!(sanitize_diff_preview_cell("", 20), "（空）");
        assert_eq!(
            sanitize_diff_preview_cell("第一行\r\n第二行\n第三行", 20),
            "第一行↵第二行↵第三行"
        );
        assert_eq!(sanitize_diff_preview_cell("abcdefghij", 5), "abcde…");

        // 3) High-risk confirmation detection distinguishes Python disk exports & destructive ops from standard edits
        let env = crate::test_env::TestEnv::new("ai_ui_polish_helpers");
        let export_dir = env.path("exports");
        std::fs::create_dir_all(&export_dir).unwrap();
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.set_sandbox_output_dir(app.doc_uid, Some(export_dir));
        app.ai.pending_python = Some(PendingPythonConfirm {
            summary: "读取并统计".into(),
            code: "wb_set_cell(1, 1, 'ok')".into(),
            code_open: false,
        });
        assert!(!app.pending_confirmation_is_high_risk());
        app.ai.pending_python.as_mut().unwrap().code =
            "export_new_xlsx('/output/report.xlsx', wb)".into();
        assert!(app.pending_confirmation_is_high_risk());
        app.ai.pending_python = None;
        app.ai.confirmation_label = Some("清空内容 Sheet1!A1:D100".into());
        assert!(app.pending_confirmation_is_high_risk());
    }

    #[test]
    fn ai_ux_high_risk_confirm_omits_turbo_and_medium_risk_keeps_auto() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_ux_high_risk_no_turbo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
        app.ai.cfg.base_url = "http://127.0.0.1:9/v1".into();
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(100.0),
                formula: None,
            },
        );
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };

        // 1) High-risk operation (`clear_contents`): `pending_confirmation_allows_auto() == false`
        //    -> ONLY 「执行此操作」 & 「取消」 (plus preview jump), NEVER 「切至跳过确认继续」 or 「切至自动继续」!
        app.ai.confirmation_label = Some("清空内容 · Sheet1!A1:B2".into());
        app.ai.pending_preview = Some(Arc::new(AiPendingPreview {
            sheet_idx: 0,
            rects: vec![(0, 0, 1, 1)],
            cells: vec![(0, 0, "100".into(), String::new())],
        }));
        assert!(!app.pending_confirmation_allows_auto());
        let out = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("执行此操作"), "{joined}");
        assert!(joined.contains("取消"), "{joined}");
        assert!(
            !joined.contains("切至极速继续") && !joined.contains("切至跳过确认继续"),
            "high-risk confirmation card must NEVER render 「切至跳过确认继续」:\n{joined}"
        );
        assert!(
            !joined.contains("切至自动继续"),
            "high-risk confirmation card must not render 「切至自动继续」:\n{joined}"
        );

        // 2) Medium-risk operation in Confirm mode (`set_cells` overwriting 1 cell)
        //    -> allows 「切至自动继续」, STILL never renders 「切至跳过确认继续」!
        app.start_ai_prompt_with_wire("改写 A1".into(), None);
        app.ai.confirmation_label = Some("覆盖「Sheet1」中已有内容的 1 个单元格：A1".into());
        app.ai.pending_preview = Some(Arc::new(AiPendingPreview {
            sheet_idx: 0,
            rects: vec![(0, 0, 0, 0)],
            cells: vec![(0, 0, "100".into(), "200".into())],
        }));
        app.ai.pending_approval = Some(crate::ai_runtime::protocol::ApprovalRequest {
            approval_id: 1,
            turn_id: 1,
            call_id: "call_med".into(),
            tool_name: "set_cells".into(),
            risk: crate::ai_runtime::protocol::RiskLevel::ReversibleWrite,
            summary: "覆盖「Sheet1」中已有内容的 1 个单元格：A1".into(),
            detail: None,
            suggested_session_rule: Some(crate::ai_runtime::protocol::ApprovalRule::PatchCategory {
                category: "set_cells".into(),
            }),
            preview: None,
            captured_revision: None,
        });
        assert!(app.pending_confirmation_allows_auto());
        assert!(!app.pending_confirmation_is_high_risk());
        let out2 = ctx.run(raw, |ctx| app.draw_ai_panel(ctx));
        let mut texts2 = Vec::new();
        for cs in &out2.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts2);
        }
        let joined2 = texts2.join("\n");
        assert!(joined2.contains("允许本次") || joined2.contains("执行此操作"), "{joined2}");
        assert!(joined2.contains("切至自动继续"), "{joined2}");
        assert!(joined2.contains("拒绝") || joined2.contains("取消"), "{joined2}");
        assert!(!joined2.contains("切至极速继续") && !joined2.contains("切至跳过确认继续"), "{joined2}");
        app.stop_ai_generation();
    }

    #[test]
    fn ai_ux_turbo_requires_confirmation_and_does_not_persist_across_restarts() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        fn find_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_center(inner, needle, out),
                    _ => {}
                }
            }
        }

        let env = crate::test_env::TestEnv::new("ai_ux_turbo_guard");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
        app.ai.cfg.try_save().unwrap();

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
        }
        let mut turbo_pos = None;
        for cs in &out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "跳过确认", &mut turbo_pos);
        }
        let turbo_pos = turbo_pos.expect("composer 跳过确认 pill should render");

        // 1) Clicking 「跳过确认」 does NOT immediately arm Turbo; it shows a high-risk confirmation prompt!
        for pressed in [true, false] {
            let mut click = raw.clone();
            click.events = vec![
                egui::Event::PointerMoved(turbo_pos),
                egui::Event::PointerButton {
                    pos: turbo_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
        }
        assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Confirm);
        assert_eq!(app.ai.pending_turbo_confirm, Some(PendingTurboConfirm::Composer));

        let mut confirm_out = None;
        for _ in 0..3 {
            confirm_out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
        }
        let mut texts = Vec::new();
        let mut confirm_btn_pos = None;
        for cs in &confirm_out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "确认跳过",
                &mut confirm_btn_pos,
            );
        }
        let joined = texts.join("\n");
        assert!(joined.contains("本次会话跳过确认？"), "{joined}");
        assert!(joined.contains("删除行列") && joined.contains("清空数据"), "{joined}");
        let confirm_btn_pos = confirm_btn_pos.expect("confirm turbo button should render");

        // 2) Confirming enables Turbo for current session ONLY; disk config never persists `turbo`!
        for pressed in [true, false] {
            let mut click = raw.clone();
            click.events = vec![
                egui::Event::PointerMoved(confirm_btn_pos),
                egui::Event::PointerButton {
                    pos: confirm_btn_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
        }
        assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Turbo);
        assert!(app.ai.pending_turbo_confirm.is_none());

        // Reloading config from disk must NOT restore Turbo!
        let reloaded = AiConfig::load();
        assert_eq!(
            reloaded.execution_mode,
            AiExecutionMode::Confirm,
            "session-only Turbo must leave saved Confirm preference intact"
        );

        // Even saving a Turbo AiConfig or loading legacy `execution_mode=turbo` falls back to safe Auto.
        let cfg_file = env.path("turbo_fallback.ini");
        app.ai.cfg.try_save_to(&cfg_file).unwrap();
        let disk = std::fs::read_to_string(&cfg_file).unwrap();
        assert!(!disk.contains("execution_mode=turbo"), "{disk}");
        assert_eq!(AiConfig::load_from(&cfg_file).execution_mode, AiExecutionMode::Auto);

        std::fs::write(&cfg_file, "execution_mode=turbo\ndisplay_name=DeepSeek Local H200\n")
            .unwrap();
        let legacy = AiConfig::load_from(&cfg_file);
        assert_eq!(legacy.execution_mode, AiExecutionMode::Auto);
        assert_eq!(legacy.display_name, "AI 助手");
    }

    #[test]
    fn ai_ux_new_chat_requires_confirmation_and_earlier_edits_show_ctrl_z_note() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        fn find_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_center(inner, needle, out),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_ux_new_chat_confirm");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.messages.push(AiMessage {
            role: AiRole::User,
            content: "第一轮修改".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: "已完成第一轮修改。".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let tool1 = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"edits": [{"cell": "A1", "value": 1}]}),
        };
        let AiToolOutput::Ready(_, res1) = app.execute_ai_tool(&tool1, &ctx) else {
            panic!("expected immediate tool1 result");
        };
        assert_eq!(res1["ok"], true);
        app.ai.messages.push(AiMessage {
            role: AiRole::User,
            content: "第二轮修改".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: "已完成第二轮修改。".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let tool2 = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"edits": [{"cell": "A1", "value": 2}]}),
        };
        let AiToolOutput::Ready(_, res2) = app.execute_ai_tool(&tool2, &ctx) else {
            panic!("expected immediate tool2 result");
        };
        assert_eq!(res2["ok"], true);

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let out = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        let mut texts = Vec::new();
        let mut new_chat_pos = None;
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            find_text_center(std::slice::from_ref(&cs.shape), "新对话", &mut new_chat_pos);
        }
        let joined = texts.join("\n");
        assert!(
            joined.contains("已修改表格（可用 Ctrl+Z 撤销）"),
            "earlier edited assistant turn should clarify Ctrl+Z undo:\n{joined}"
        );
        assert!(joined.contains("撤销本轮表格编辑"), "{joined}");

        // Clicking 「新对话」 once opens inline confirm bar without immediately wiping messages
        let new_chat_pos = new_chat_pos.expect("新对话 button should render");
        for pressed in [true, false] {
            let mut click = raw.clone();
            click.events = vec![
                egui::Event::PointerMoved(new_chat_pos),
                egui::Event::PointerButton {
                    pos: new_chat_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
        }
        assert_eq!(app.ai.messages.len(), 4, "single click must not immediately wipe chat");
        assert!(app.ai.confirm_new_chat);

        let confirm_out = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        let mut ctexts = Vec::new();
        let mut confirm_clear_pos = None;
        for cs in &confirm_out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut ctexts);
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "确认清空",
                &mut confirm_clear_pos,
            );
        }
        let cjoined = ctexts.join("\n");
        assert!(cjoined.contains("开始新对话？"), "{cjoined}");
        assert!(cjoined.contains("Ctrl+Z"), "{cjoined}");

        // Clicking 「确认清空」 wipes messages cleanly
        let confirm_clear_pos = confirm_clear_pos.expect("确认清空 button should render");
        for pressed in [true, false] {
            let mut click = raw.clone();
            click.events = vec![
                egui::Event::PointerMoved(confirm_clear_pos),
                egui::Event::PointerButton {
                    pos: confirm_clear_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
        }
        assert!(app.ai.messages.is_empty());
        assert!(!app.ai.confirm_new_chat);
    }

    #[test]
    fn ai_ux_single_cell_chip_friendly_http_errors_and_collapsible_settings() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        fn find_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text.contains(needle) && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_center(inner, needle, out),
                    _ => {}
                }
            }
        }

        // 1) Single-cell vs range selection chip helper
        assert_eq!(format_ai_selection_chip("雷达", (0, 0, 0, 0)), "雷达!A1");
        assert_eq!(format_ai_selection_chip("雷达", (1, 2, 1, 2)), "雷达!C2");
        assert_eq!(format_ai_selection_chip("雷达", (0, 0, 3, 2)), "雷达!A1:C4");

        // 2) HTTP errors keep plain Chinese primary summary and isolate HTTP code/JSON in technical details
        for (status, body) in [
            (401, r#"{"error":{"message":"invalid_api_key"}}"#),
            (404, r#"{"error":{"message":"route not found"}}"#),
            (429, r#"{"error":{"message":"rate limit exceeded"}}"#),
            (502, "<html>Bad Gateway</html>"),
            (400, r#"{"error":{"message":"model does not support tools"}}"#),
            (400, r#"{"error":{"message":"maximum context length exceeded"}}"#),
        ] {
            let full = crate::ai_runtime::provider::classify_http_status(status, body)
                .message()
                .to_owned();
            let (summary, details) = split_ai_error(&full);
            assert!(
                !summary.contains("HTTP ") && !summary.contains("Base URL") && !summary.contains('{'),
                "primary error summary for {status} leaked technical jargon: {summary}"
            );
            let details = details.expect("HTTP error should include collapsible technical details");
            assert!(
                details.contains(&format!("HTTP {status}")),
                "technical details missing status code: {details}"
            );
        }
        let err_404 = crate::ai_runtime::provider::classify_http_status(
            404,
            r#"{"error":"not_found_detail"}"#,
        )
        .message()
        .to_owned();
        assert!(split_ai_error(&err_404).0.contains("接口地址"));

        // 3) Render panel: single-cell chip renders `雷达!A1` (NOT `雷达!A1:A1`),
        //    error banner hides HTTP details behind collapsible 「查看技术详情」,
        //    and settings hides low-level protocol flags inside 「高级连接设置」.
        let _env = crate::test_env::TestEnv::new("ai_ux_chip_err_settings");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheet_mut(0).name = "雷达".into();
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.ai.open = true;
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: Some(err_404),
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let out = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        let mut texts = Vec::new();
        let mut details_btn_pos = None;
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "查看技术详情",
                &mut details_btn_pos,
            );
        }
        let joined = texts.join("\n");
        assert!(joined.contains("雷达!A1"), "{joined}");
        assert!(!joined.contains("雷达!A1:A1"), "{joined}");
        assert!(joined.contains("查看技术详情"), "{joined}");
        assert!(
            !joined.contains("HTTP 404") && !joined.contains("not_found_detail"),
            "technical details should start collapsed:\n{joined}"
        );

        // Expand 「查看技术详情」 -> technical HTTP status + preview become visible
        let details_btn_pos = details_btn_pos.expect("查看技术详情 toggle should render");
        for pressed in [true, false] {
            let mut click = raw.clone();
            click.events = vec![
                egui::Event::PointerMoved(details_btn_pos),
                egui::Event::PointerButton {
                    pos: details_btn_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
        }
        let expanded_out = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
        let mut etexts = Vec::new();
        for cs in &expanded_out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut etexts);
        }
        let ejoined = etexts.join("\n");
        assert!(ejoined.contains("收起技术详情"), "{ejoined}");
        assert!(ejoined.contains("HTTP 404") && ejoined.contains("not_found_detail"), "{ejoined}");

        // Settings card: core fields clean, low-level flags tucked under 「高级连接设置」
        app.ai.settings_open = true;
        app.ai.advanced_settings_open = false;
        let mut set_out = None;
        for _ in 0..3 {
            set_out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
        }
        let mut stexts = Vec::new();
        let mut adv_toggle_pos = None;
        for cs in &set_out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut stexts);
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "高级连接设置",
                &mut adv_toggle_pos,
            );
        }
        let sjoined = stexts.join("\n");
        assert!(sjoined.contains("接口地址"), "{sjoined}");
        assert!(sjoined.contains("模型名称 / ID"), "{sjoined}");
        assert!(sjoined.contains("访问密钥 (API Key)"), "{sjoined}");
        assert!(sjoined.contains("高级连接设置"), "{sjoined}");
        assert!(
            !sjoined.contains("DeepSeek Local H200")
                && !sjoined.contains("接口地址 (OpenAI 兼容)")
                && !sjoined.contains("兼容缺少 SSE 结束空行的旧网关")
                && !sjoined.contains("启用原生工具调用"),
            "advanced protocol flags and hardware jargon must stay hidden:\n{sjoined}"
        );

        let adv_toggle_pos = adv_toggle_pos.expect("高级连接设置 toggle should render");
        for pressed in [true, false] {
            let mut click = raw.clone();
            click.events = vec![
                egui::Event::PointerMoved(adv_toggle_pos),
                egui::Event::PointerButton {
                    pos: adv_toggle_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
        }
        assert!(app.ai.advanced_settings_open);
        let mut adv_out = None;
        for _ in 0..3 {
            adv_out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
        }
        let mut atexts = Vec::new();
        for cs in &adv_out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut atexts);
        }
        let ajoined = atexts.join("\n");
        assert!(ajoined.contains("启用原生工具调用"), "{ajoined}");
        assert!(ajoined.contains("兼容旧版流式网关"), "{ajoined}");
    }

    #[test]
    fn ai_auto_mode_confirms_bulk_overwrites_and_allows_small_writes() {
        let _env = crate::test_env::TestEnv::new("ai_auto_bulk_overwrite");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.cfg.execution_mode = AiExecutionMode::Auto;

        // Populate 55 existing non-blank cells in A1:A55
        for r in 0..55u32 {
            app.wb.sheet_mut(0).set(
                r,
                0,
                Cell {
                    value: Value::Number((r + 1) as f64),
                    formula: None,
                },
            );
        }

        // 1) Small overwrite (5 cells) in Auto mode does NOT require confirmation
        let small_edits: Vec<_> = (1..=5)
            .map(|r| json!({"cell": format!("A{r}"), "value": r * 10}))
            .collect();
        let mut small_call = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"sheet": "Sheet1", "edits": small_edits}),
        };
        assert!(!app.ai_call_requires_confirmation_in_mode(&small_call, AiExecutionMode::Auto));
        assert!(app.stage_ai_confirmation(&mut small_call).unwrap().is_none());

        // 2) Bulk overwrite (>= 50 existing cells) via set_cells MUST confirm in Auto mode
        let bulk_edits: Vec<_> = (1..=50)
            .map(|r| json!({"cell": format!("A{r}"), "value": r * 100}))
            .collect();
        let mut bulk_call = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"sheet": "Sheet1", "edits": bulk_edits}),
        };
        assert!(app.ai_call_requires_confirmation_in_mode(&bulk_call, AiExecutionMode::Auto));
        assert!(!app.ai_call_requires_confirmation_in_mode(&bulk_call, AiExecutionMode::Turbo));
        let staged = app.stage_ai_confirmation(&mut bulk_call).unwrap();
        assert!(
            staged.as_deref().is_some_and(|s| s.contains("50 个单元格")),
            "bulk overwrite in Auto should stage confirmation: {staged:?}"
        );

        // 3) Bulk overwrite via fill_formula_range over A1:A50 confirms in Auto; blank B1:B60 does not
        let mut bulk_fill = ToolCallSpec {
            name: "fill_formula_range".into(),
            arguments: json!({"sheet": "Sheet1", "range": "A1:A50", "formula": "=1+1"}),
        };
        assert!(app.ai_call_requires_confirmation_in_mode(&bulk_fill, AiExecutionMode::Auto));
        assert!(app.stage_ai_confirmation(&mut bulk_fill).unwrap().is_some());

        let mut blank_fill = ToolCallSpec {
            name: "fill_formula_range".into(),
            arguments: json!({"sheet": "Sheet1", "range": "B1:B60", "formula": "=1+1"}),
        };
        assert!(!app.ai_call_requires_confirmation_in_mode(&blank_fill, AiExecutionMode::Auto));
        assert!(app.stage_ai_confirmation(&mut blank_fill).unwrap().is_none());
    }

    #[test]
    fn ai_turbo_save_settings_and_session_auto_preserve_saved_confirm_mode() {
        fn find_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text == needle && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_center(inner, needle, out),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_turbo_session_persist_guard");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.cfg.api_key = "test-api-key".into();
        app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
        app.ai.persisted_exec_mode = AiExecutionMode::Confirm;
        app.ai.cfg.try_save().unwrap();

        // 1) Session-only "本次会话切至自动继续" switches active mode to Auto without overwriting Confirm on disk
        app.set_ai_execution_mode_with_persist(AiExecutionMode::Auto, false, &ctx);
        assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Auto);
        assert_eq!(app.ai.persisted_exec_mode, AiExecutionMode::Confirm);
        assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);

        // 2) Enable session-only Turbo, open Settings, edit model name, click 「保存设置」
        //    -> saved disk preference must remain Confirm (NOT leak into Auto)!
        app.set_ai_execution_mode(AiExecutionMode::Turbo, &ctx);
        assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Turbo);
        app.ai.settings_open = true;
        app.ai.draft_cfg = app.ai.cfg.clone();
        app.ai.draft_cfg.model = "custom-model-v2".into();
        app.ai.draft_mode_explicitly_set = false;

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
        }
        let mut save_pos = None;
        for cs in &out.unwrap().shapes {
            find_text_center(std::slice::from_ref(&cs.shape), "保存设置", &mut save_pos);
        }
        let save_pos = save_pos.expect("保存设置 button should render");
        for pressed in [true, false] {
            let mut click = raw.clone();
            click.events = vec![
                egui::Event::PointerMoved(save_pos),
                egui::Event::PointerButton {
                    pos: save_pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
        }

        assert_eq!(app.ai.cfg.model, "custom-model-v2");
        assert_eq!(app.ai.cfg.execution_mode, AiExecutionMode::Turbo);
        let on_disk = AiConfig::load();
        assert_eq!(on_disk.model, "custom-model-v2");
        assert_eq!(
            on_disk.execution_mode,
            AiExecutionMode::Confirm,
            "saving Settings while in session-only Turbo must NOT upgrade Confirm -> Auto on disk"
        );

        // 3) Explicit persisted Auto after session-only Auto MUST flush `auto` to `ai.ini`
        app.set_ai_execution_mode_with_persist(AiExecutionMode::Auto, false, &ctx);
        assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);
        app.set_ai_execution_mode(AiExecutionMode::Auto, &ctx);
        assert_eq!(app.ai.persisted_exec_mode, AiExecutionMode::Auto);
        assert_eq!(
            AiConfig::load().execution_mode,
            AiExecutionMode::Auto,
            "explicitly choosing persistent Auto after session-only Auto must save to ai.ini"
        );
    }

    #[test]
    fn ai_multi_turn_undo_works_after_readonly_qa_and_on_non_overlapping_earlier_turn() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_multi_turn_undo");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.bound_doc_uid = Some(app.doc_uid);

        // Turn 1: AI edits A1 = 100
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: "第一轮修改 A1".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let tc1 = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"sheet": "Sheet1", "edits": [{"cell": "A1", "value": 100}]}),
        };
        app.apply_ai_write_tool_for_test(&tc1, false).unwrap();

        // Turn 2: AI edits B1 = 200 (non-overlapping)
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: "第二轮修改 B1".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let tc2 = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"sheet": "Sheet1", "edits": [{"cell": "B1", "value": 200}]}),
        };
        app.apply_ai_write_tool_for_test(&tc2, false).unwrap();

        // Turn 3: Follow-up read-only Q&A (no edits, shifts `is_last`)
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: "这是只读解释，没有改表。".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| app.draw_ai_panel(ctx));
        let mut texts = Vec::new();
        for cs in &out.shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let undo_btn_count = texts.iter().filter(|t| t.as_str() == "撤销本轮表格编辑").count();
        assert_eq!(
            undo_btn_count, 2,
            "both Turn 1 and Turn 2 should offer one-click undo even after a read-only Q&A turn"
        );

        // Selectively undo Turn 1 (msg index 0) -> A1 reverts while B1 stays 200
        app.undo_ai_message(0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(200.0));

        // `undo_last_ai_change` finds the latest edited turn (Turn 2, despite Turn 3 being last)
        app.undo_last_ai_change();
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Empty);
    }

    #[test]
    fn ai_ux_settings_reasoning_effort_selector_and_persist() {
        use crate::ai_runtime::ReasoningEffort;

        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        fn find_last_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            exact: bool,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        let matched = if exact {
                            ts.galley.job.text == needle
                        } else {
                            ts.galley.job.text.contains(needle)
                        };
                        if matched {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => {
                        find_last_text_center(inner, needle, exact, out)
                    }
                    _ => {}
                }
            }
        }
        fn click_at(
            ctx: &egui::Context,
            app: &mut SheetApp,
            raw: &egui::RawInput,
            pos: egui::Pos2,
        ) {
            for pressed in [true, false] {
                let mut click = raw.clone();
                click.events = vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
                let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_ux_settings_reasoning_effort");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.cfg.api_key = "test-effort-key".into();
        app.ai.settings_open = true;
        app.ai.draft_cfg = app.ai.cfg.clone();
        assert_eq!(app.ai.cfg.reasoning_effort, None);

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 900.0),
            )),
            ..Default::default()
        };

        let render = |app: &mut SheetApp| -> (Vec<String>, egui::FullOutput) {
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
            }
            let out = out.unwrap();
            let mut texts = Vec::new();
            for cs in &out.shapes {
                collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            }
            (texts, out)
        };

        // 1) Initial settings render shows 「思考强度」, default option, and compatibility hint.
        let (texts, out) = render(&mut app);
        let joined = texts.join("\n");
        assert!(joined.contains("思考强度"), "{joined}");
        assert!(joined.contains("默认（由模型决定）"), "{joined}");
        assert!(
            joined.contains("Responses API 思维摘要") && joined.contains("DeepSeek 思考模式"),
            "missing compatibility hint:\n{joined}"
        );

        // 2) Open combo box and verify all 8 choices render cleanly.
        let mut trigger_pos = None;
        for cs in &out.shapes {
            find_last_text_center(
                std::slice::from_ref(&cs.shape),
                "默认（由模型决定）",
                true,
                &mut trigger_pos,
            );
        }
        let trigger_pos = trigger_pos.expect("reasoning_effort combo trigger should render");
        click_at(&ctx, &mut app, &raw, trigger_pos);

        let (pop_texts, pop_out) = render(&mut app);
        let pop_joined = pop_texts.join("\n");
        for expected in [
            "默认（由模型决定）",
            "关闭 (none)",
            "极低 (minimal)",
            "低 (low)",
            "中 (medium)",
            "高 (high)",
            "超高 (xhigh)",
            "最大 (max)",
        ] {
            assert!(
                pop_joined.contains(expected),
                "missing option `{expected}` in combo popup:\n{pop_joined}"
            );
        }

        // 3) Select `关闭 (none)` -> `超高 (xhigh)` -> `最大 (max)` via real combo clicks.
        let pick_option = |app: &mut SheetApp,
                           trigger_label: &str,
                           option_label: &str,
                           already_open: bool,
                           initial_out: Option<egui::FullOutput>| {
            let popup_out = if already_open {
                initial_out.unwrap()
            } else {
                let (_, cur_out) = {
                    let mut out = None;
                    for _ in 0..2 {
                        out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
                    }
                    ((), out.unwrap())
                };
                let mut tpos = None;
                for cs in &cur_out.shapes {
                    find_last_text_center(
                        std::slice::from_ref(&cs.shape),
                        trigger_label,
                        true,
                        &mut tpos,
                    );
                }
                let tpos = tpos.unwrap_or_else(|| panic!("trigger `{trigger_label}` not found"));
                click_at(&ctx, app, &raw, tpos);
                let mut out = None;
                for _ in 0..2 {
                    out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
                }
                out.unwrap()
            };
            let mut opt_pos = None;
            for cs in &popup_out.shapes {
                find_last_text_center(
                    std::slice::from_ref(&cs.shape),
                    option_label,
                    true,
                    &mut opt_pos,
                );
            }
            let opt_pos = opt_pos.unwrap_or_else(|| panic!("option `{option_label}` not found"));
            click_at(&ctx, app, &raw, opt_pos);
        };

        pick_option(&mut app, "默认（由模型决定）", "关闭 (none)", true, Some(pop_out));
        assert_eq!(app.ai.draft_cfg.reasoning_effort, Some(ReasoningEffort::None));

        pick_option(&mut app, "关闭 (none)", "超高 (xhigh)", false, None);
        assert_eq!(app.ai.draft_cfg.reasoning_effort, Some(ReasoningEffort::XHigh));

        pick_option(&mut app, "超高 (xhigh)", "最大 (max)", false, None);
        assert_eq!(app.ai.draft_cfg.reasoning_effort, Some(ReasoningEffort::Max));

        // 4) Save Settings persists `max` to isolated ai.ini and closes Settings.
        let (_, pre_save_out) = render(&mut app);
        let mut save_pos = None;
        for cs in &pre_save_out.shapes {
            find_last_text_center(
                std::slice::from_ref(&cs.shape),
                "保存设置",
                true,
                &mut save_pos,
            );
        }
        click_at(&ctx, &mut app, &raw, save_pos.expect("保存设置 button"));
        assert!(!app.ai.settings_open);
        assert_eq!(app.ai.cfg.reasoning_effort, Some(ReasoningEffort::Max));
        assert_eq!(AiConfig::load().reasoning_effort, Some(ReasoningEffort::Max));

        // 5) Reset Defaults restores draft to `None` and saving persists `default`.
        app.ai.settings_open = true;
        app.ai.draft_cfg = app.ai.cfg.clone();
        let (_, reset_view_out) = render(&mut app);
        let mut reset_pos = None;
        for cs in &reset_view_out.shapes {
            find_last_text_center(
                std::slice::from_ref(&cs.shape),
                "恢复默认",
                true,
                &mut reset_pos,
            );
        }
        click_at(&ctx, &mut app, &raw, reset_pos.expect("恢复默认 button"));
        assert_eq!(app.ai.draft_cfg.reasoning_effort, None);
        app.ai.draft_cfg.api_key = "test-effort-key".into();
        let (_, save_default_out) = render(&mut app);
        let mut save2_pos = None;
        for cs in &save_default_out.shapes {
            find_last_text_center(
                std::slice::from_ref(&cs.shape),
                "保存设置",
                true,
                &mut save2_pos,
            );
        }
        click_at(&ctx, &mut app, &raw, save2_pos.expect("保存设置 button"));
        assert_eq!(app.ai.cfg.reasoning_effort, None);
        assert_eq!(AiConfig::load().reasoning_effort, None);
    }

    #[test]
    fn ai_ux_interleaved_timeline_reasoning_lifecycle_tool_details_and_events() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        fn find_text_center(
            shapes: &[egui::epaint::Shape],
            needle: &str,
            out: &mut Option<egui::Pos2>,
        ) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => {
                        if ts.galley.job.text.contains(needle) && out.is_none() {
                            *out = Some(ts.visual_bounding_rect().center());
                        }
                    }
                    egui::epaint::Shape::Vec(inner) => find_text_center(inner, needle, out),
                    _ => {}
                }
            }
        }
        fn click_at(
            ctx: &egui::Context,
            app: &mut SheetApp,
            raw: &egui::RawInput,
            pos: egui::Pos2,
        ) {
            for pressed in [true, false] {
                let mut click = raw.clone();
                click.events = vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ];
                let _ = ctx.run(click, |ctx| app.draw_ai_panel(ctx));
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_ux_interleaved_timeline");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 1400.0),
            )),
            ..Default::default()
        };

        let render = |app: &mut SheetApp| -> (String, egui::FullOutput) {
            let mut out = None;
            for _ in 0..2 {
                out = Some(ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx)));
            }
            let out = out.unwrap();
            let mut texts = Vec::new();
            for cs in &out.shapes {
                collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            }
            (texts.join("\n"), out)
        };

        // Phase 1: Live streaming reasoning is auto-expanded.
        app.ai.busy = true;
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: "先检查营收表结构与成本列".into(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: vec![AiTimelineEntry::new(
                AiTimelineKind::Reasoning {
                    item_id: 101,
                    round: 1,
                    text: "先检查营收表结构与成本列".into(),
                    char_count: "先检查营收表结构与成本列".chars().count(),
                    live: true,
                },
                true,
            )],
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        let (live_joined, _) = render(&mut app);
        assert!(live_joined.contains("正在思考 · 第 1 轮"), "{live_joined}");
        assert!(
            live_joined.contains("先检查营收表结构与成本列"),
            "live reasoning must auto-expand:\n{live_joined}"
        );

        // Phase 2: Completing reasoning auto-collapses when `!user_toggled`, then manual click
        // sets `user_toggled = true`, invalidates `card_heights`, and stays expanded.
        app.ai.busy = false;
        {
            let entry = &mut app.ai.messages[0].timeline[0];
            if let AiTimelineKind::Reasoning { live, .. } = &mut entry.kind {
                *live = false;
            }
            if !entry.user_toggled {
                entry.expanded = false;
            }
        }
        let (done_joined, done_out) = render(&mut app);
        assert!(done_joined.contains("思考过程 · 第 1 轮（约 12 字）"), "{done_joined}");
        assert!(
            !done_joined.contains("先检查营收表结构与成本列"),
            "completed reasoning must auto-collapse when not user_toggled:\n{done_joined}"
        );
        let mut reason_hdr_pos = None;
        for cs in &done_out.shapes {
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "思考过程 · 第 1 轮",
                &mut reason_hdr_pos,
            );
        }
        click_at(&ctx, &mut app, &raw, reason_hdr_pos.expect("reasoning header"));
        assert!(app.ai.messages[0].timeline[0].expanded);
        assert!(app.ai.messages[0].timeline[0].user_toggled);
        assert!(
            !app.ai.card_heights.contains_key(&0),
            "toggling a timeline node must invalidate cached card height"
        );
        let (reopened_joined, _) = render(&mut app);
        assert!(reopened_joined.contains("先检查营收表结构与成本列"), "{reopened_joined}");

        // Phase 3: Rich interleaved card with all 7 timeline kinds + cached final Markdown.
        app.ai.messages.clear();
        app.ai.card_heights.clear();
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: "## 最终结论\n\n核算已完成，合计 **128** 元。".into(),
            reasoning: "第一轮分析数据区域".into(),
            reasoning_open: false,
            tool_logs: vec!["Python 核算汇总完成".into()],
            timeline: vec![
                AiTimelineEntry::new(
                    AiTimelineKind::Reasoning {
                        item_id: 201,
                        round: 1,
                        text: "第一轮分析数据区域".into(),
                        char_count: "第一轮分析数据区域".chars().count(),
                        live: false,
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::AssistantNote {
                        item_id: 202,
                        text: "先运行 Python 脚本核算差异。".into(),
                    },
                    true,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::ToolCall {
                        call_id: "call_py_ui".into(),
                        tool_name: "run_python".into(),
                        title: "Python · 核算汇总".into(),
                        arguments_json: "{\"code\":\"total = 100 + 28\\nprint(total)\",\"summary\":\"核算汇总\"}".into(),
                        python_code: Some("total = 100 + 28\nprint(total)".into()),
                        python_meta: Some("{\n  \"summary\": \"核算汇总\"\n}".into()),
                        status: AiTimelineToolStatus::Ok,
                        output_summary: "Python 核算汇总完成".into(),
                        output_detail: "stdout:\n128\n\n{\n  \"ok\": true\n}".into(),
                        duration_ms: 128,
                        live_progress: None,
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::SkillLoaded {
                        call_id: "call_skill_ui".into(),
                        skill_id: "ledger_reconcile".into(),
                        skill_name: "账表核销".into(),
                        description: "多表逐笔核销与差异追踪规范".into(),
                        instructions_preview: "优先使用 reconcile_ledgers 执行分次付款核销".into(),
                        duration_ms: 9,
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::Steer {
                        item_id: 205,
                        text: "请只核对华东区并保留明细".into(),
                        attachments: vec!["/input/east.csv".into()],
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::ApprovalDenied {
                        call_id: "call_deny_ui".into(),
                        tool_name: "set_cells".into(),
                        reason: "不要改动原表第一行".into(),
                    },
                    false,
                ),
                AiTimelineEntry::new(
                    AiTimelineKind::Compacted {
                        mode_label: "语义摘要".into(),
                        before_items: 18,
                        after_items: 5,
                        before_tokens: 9600,
                        after_tokens: 2400,
                        summary_preview: Some("已保留华东区核销关键结果与未收齐订单摘要".into()),
                    },
                    false,
                ),
            ],
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let (collapsed_joined, collapsed_out) = render(&mut app);
        for must_show in [
            "思考过程 · 第 1 轮",
            "先运行 Python 脚本核算差异。",
            "Python 核算汇总完成",
            "128 ms",
            "已加载技能 · 账表核销",
            "9 ms",
            "插话纠偏",
            "请只核对华东区并保留明细",
            "审批已拒绝 · set_cells",
            "不要改动原表第一行",
            "上下文已压缩",
            "最终结论",
        ] {
            assert!(
                collapsed_joined.contains(must_show),
                "collapsed timeline missing `{must_show}`:\n{collapsed_joined}"
            );
        }
        assert!(
            !collapsed_joined.contains("total = 100 + 28")
                && !collapsed_joined.contains("优先使用 reconcile_ledgers")
                && !collapsed_joined.contains("已保留华东区核销关键结果"),
            "expandable timeline payloads must start collapsed:\n{collapsed_joined}"
        );

        // Expand ToolCall -> shows Python code, args metadata, output detail, and duration_ms.
        let mut py_pos = None;
        for cs in &collapsed_out.shapes {
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "Python 核算汇总完成",
                &mut py_pos,
            );
        }
        click_at(&ctx, &mut app, &raw, py_pos.expect("run_python timeline row"));
        assert!(app.ai.messages[0].timeline[2].expanded);
        let (py_joined, py_out) = render(&mut app);
        for detail in [
            "Python 代码",
            "total = 100 + 28",
            "调用参数",
            "返回结果",
            "128",
            "耗时 128 ms",
        ] {
            assert!(
                py_joined.contains(detail),
                "expanded run_python missing `{detail}`:\n{py_joined}"
            );
        }

        // Expand SkillLoaded -> shows description & instructions preview.
        let mut skill_pos = None;
        for cs in &py_out.shapes {
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "已加载技能 · 账表核销",
                &mut skill_pos,
            );
        }
        click_at(&ctx, &mut app, &raw, skill_pos.expect("SkillLoaded row"));
        assert!(app.ai.messages[0].timeline[3].expanded);
        let (skill_joined, skill_out) = render(&mut app);
        assert!(skill_joined.contains("多表逐笔核销与差异追踪规范"), "{skill_joined}");
        assert!(skill_joined.contains("优先使用 reconcile_ledgers"), "{skill_joined}");

        // Expand Compacted -> shows summary preview.
        let mut compact_pos = None;
        for cs in &skill_out.shapes {
            find_text_center(
                std::slice::from_ref(&cs.shape),
                "上下文已压缩",
                &mut compact_pos,
            );
        }
        click_at(&ctx, &mut app, &raw, compact_pos.expect("Compacted row"));
        assert!(app.ai.messages[0].timeline[6].expanded);
        let (compact_joined, _) = render(&mut app);
        assert!(
            compact_joined.contains("已保留华东区核销关键结果与未收齐订单摘要"),
            "{compact_joined}"
        );
        assert!(
            compact_joined.contains("最终结论") && compact_joined.contains("128"),
            "final Markdown answer must stay visible alongside expanded timeline nodes:\n{compact_joined}"
        );
    }

    #[test]
    fn ai_ux_abort_finalizes_live_timeline_without_stranded_spinners() {
        use crate::ai_runtime::protocol::{ApprovalDecision, ApprovalRequest, RiskLevel};

        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_ux_abort_finalizes_timeline");
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1440.0, 960.0),
            )),
            ..Default::default()
        };

        let make_live_msg = || AiMessage {
            role: AiRole::Assistant,
            content: String::new(),
            reasoning: "正在分析表格".into(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: vec![
                AiTimelineEntry::new(
                    AiTimelineKind::Reasoning {
                        item_id: 1,
                        round: 1,
                        text: "自动折叠思考".into(),
                        char_count: "自动折叠思考".chars().count(),
                        live: true,
                    },
                    true,
                ),
                AiTimelineEntry {
                    kind: AiTimelineKind::Reasoning {
                        item_id: 2,
                        round: 2,
                        text: "用户手动展开保留".into(),
                        char_count: "用户手动展开保留".chars().count(),
                        live: true,
                    },
                    expanded: true,
                    user_toggled: true,
                },
                AiTimelineEntry::new(
                    AiTimelineKind::ToolCall {
                        call_id: "call_live".into(),
                        tool_name: "run_python".into(),
                        title: "执行 Python 脚本".into(),
                        arguments_json: "{}".into(),
                        python_code: Some("print(1)".into()),
                        python_meta: None,
                        status: AiTimelineToolStatus::Running,
                        output_summary: String::new(),
                        output_detail: String::new(),
                        duration_ms: 420,
                        live_progress: Some("沙箱执行中 (0.4s)…".into()),
                    },
                    false,
                ),
            ],
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        };

        let assert_finalized = |app: &mut SheetApp, msg_idx: usize, label: &str| {
            let msg = &app.ai.messages[msg_idx];
            assert!(
                app.ai.runtime_streaming_assistant_item_id.is_none(),
                "{label}: runtime_streaming_assistant_item_id must be cleared"
            );
            assert!(
                !app.ai.card_heights.contains_key(&msg_idx),
                "{label}: card_heights[{msg_idx}] must be invalidated"
            );
            assert!(
                !msg.timeline[0].expanded
                    && matches!(
                        msg.timeline[0].kind,
                        AiTimelineKind::Reasoning { live: false, .. }
                    ),
                "{label}: auto-expanded live reasoning must collapse on abort: {:?}",
                msg.timeline[0]
            );
            assert!(
                msg.timeline[1].expanded
                    && matches!(
                        msg.timeline[1].kind,
                        AiTimelineKind::Reasoning { live: false, .. }
                    ),
                "{label}: user-toggled reasoning must stay expanded while live=false: {:?}",
                msg.timeline[1]
            );
            assert!(
                matches!(
                    &msg.timeline[2].kind,
                    AiTimelineKind::ToolCall {
                        status: AiTimelineToolStatus::Error,
                        live_progress: None,
                        ..
                    }
                ),
                "{label}: running ToolCall must transition to Error and clear live_progress: {:?}",
                msg.timeline[2]
            );
            let out = ctx.run(raw.clone(), |ctx| app.draw_ai_panel(ctx));
            let mut texts = Vec::new();
            for cs in &out.shapes {
                collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
            }
            let joined = texts.join("\n");
            assert!(
                !joined.contains("正在思考") && !joined.contains("沙箱执行中"),
                "{label}: aborted timeline must not render stranded live text:\n{joined}"
            );
        };

        // 1) Stop during abandoned initial turn (`messages.len() == 2`, empty content/tool_logs).
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.ai.open = true;
            app.ai.bound_doc_uid = Some(app.doc_uid);
            app.ai.busy = true;
            app.ai.runtime_streaming_assistant_item_id = Some(99);
            app.ai.messages = vec![
                AiMessage {
                    role: AiRole::User,
                    content: "首轮请求".into(),
                    reasoning: String::new(),
                    reasoning_open: false,
                    tool_logs: Vec::new(),
                    timeline: Vec::new(),
                    error: None,
                    undo_ids: Vec::new(),
                    exported_files: Vec::new(),
                },
                make_live_msg(),
            ];
            app.ai.card_heights.insert(1, (123, 200.0));
            app.stop_ai_generation();
            assert!(!app.ai.busy);
            assert_eq!(app.ai.messages[1].content, "已停止生成。");
            assert_finalized(&mut app, 1, "stop_ai_generation");
        }

        // 2) Workbook-switch abort in `poll_ai`.
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.ai.open = true;
            app.ensure_ai_runtime_session();
            app.ai.bound_doc_uid = Some(app.doc_uid);
            app.ai.busy = true;
            app.ai.runtime_sandbox_running = true;
            app.ai.runtime_streaming_assistant_item_id = Some(100);
            app.ai.messages.push(make_live_msg());
            app.ai.card_heights.insert(0, (456, 200.0));
            app.doc_uid = app.doc_uid.wrapping_add(1);
            app.poll_ai(&ctx);
            assert!(!app.ai.busy);
            assert!(!app.ai.runtime_sandbox_running);
            assert!(app.ai.messages[0].error.is_some());
            assert_finalized(&mut app, 0, "poll_ai doc_switch");
        }

        // 3) Workbook-switch abort in `resolve_ai_approval`.
        {
            let mut app = SheetApp::new_with_context(&ctx, None);
            app.ai.open = true;
            app.ai.bound_doc_uid = Some(app.doc_uid);
            app.ai.busy = true;
            app.ai.runtime_sandbox_running = true;
            app.ai.runtime_streaming_assistant_item_id = Some(101);
            app.ai.pending_approval = Some(ApprovalRequest {
                approval_id: 7,
                turn_id: 1,
                call_id: "call_live".into(),
                tool_name: "run_python".into(),
                risk: RiskLevel::ReversibleWrite,
                summary: "执行脚本".into(),
                detail: None,
                suggested_session_rule: None,
                preview: None,
                captured_revision: None,
            });
            app.ai.messages.push(make_live_msg());
            app.ai.card_heights.insert(0, (789, 200.0));
            app.doc_uid = app.doc_uid.wrapping_add(1);
            app.resolve_ai_approval(ApprovalDecision::Approve, &ctx);
            assert!(!app.ai.busy);
            assert!(!app.ai.runtime_sandbox_running);
            assert!(app.ai.messages[0].error.is_some());
            assert_finalized(&mut app, 0, "resolve_ai_approval doc_switch");
        }
    }

    /// F44: bounded pretty-printer matches `serde_json::to_string_pretty` below
    /// the cap and stops traversal immediately on huge payloads.
    #[test]
    fn bounded_json_pretty_printer_matches_serde_and_halts_early() {
        let sample = json!({
            "empty_arr": [],
            "empty_obj": {},
            "escaped": "a\"b\\c\n\r\t\x08\x0c\x01中文",
            "flags": [true, false, null, -42, 3.5],
            "nested": {"k": ["v1", "v2"]}
        });
        assert_eq!(
            pretty_print_json_bounded(&sample, 4_000),
            serde_json::to_string_pretty(&sample).unwrap()
        );

        let huge_array = JsonValue::Array((0..10_000).map(|i| json!(i)).collect());
        let mut printer = BoundedJsonPrettyPrinter::new(120);
        let _ = printer.write_value(&huge_array, 0);
        assert!(printer.truncated);
        assert!(
            printer.visited_nodes < 64,
            "must halt traversal at char limit, visited {} nodes",
            printer.visited_nodes
        );
        let rendered = printer.finish();
        assert!(rendered.contains("已截断"));

        let huge_py = json!({
            "code": "x = 1\n".repeat(40_000),
            "summary": "大脚本",
            "timeout_ms": 5000
        });
        let (full, code, meta) = extract_tool_call_arguments("run_python", &huge_py);
        assert!(full.contains("已截断"));
        assert!(full.chars().count() < 16_080);
        assert!(code.unwrap().contains("已截断"));
        let meta = meta.expect("non-code keys rendered");
        assert!(!meta.contains("\"code\""));
        assert!(meta.contains("大脚本"));

        let huge_out = json!({
            "stdout": "hello\n",
            "rows": (0..10_000).map(|i| json!(i)).collect::<Vec<_>>()
        });
        let detail = format_tool_output_detail(&huge_out);
        assert!(detail.starts_with("stdout:\nhello\n\n{"));
        assert!(detail.contains("已截断"));
        assert!(detail.chars().count() < 8_080);
    }

    #[test]
    fn mcp_confirmation_card_renders_distinct_title_warning_and_json_arguments() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }

        let _env = crate::test_env::TestEnv::new("ai_mcp_confirm_card_ui");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.open = true;
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.bound_session_key = Some(app.ai_session_binding_key());
        app.ai.confirmation_label = Some("调用外部 MCP 工具：erp.post_voucher".to_owned());
        app.ai.pending_approval = Some(crate::ai_runtime::protocol::ApprovalRequest {
            approval_id: 99,
            turn_id: 1,
            call_id: "call-mcp-1".to_owned(),
            tool_name: "mcp__erp__post_voucher".to_owned(),
            risk: crate::ai_runtime::protocol::RiskLevel::DestructiveOrExternal,
            summary: "调用外部 MCP 工具：erp.post_voucher".to_owned(),
            detail: Some("{\n  \"voucher_no\": \"V-2026-001\",\n  \"amount\": 9800\n}".to_owned()),
            suggested_session_rule: None,
            preview: None,
            captured_revision: Some(crate::ai_runtime::protocol::WorkbookRevision::new(1, 1, 1)),
        });

        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..Default::default()
        };
        let out = ctx.run(raw, |ctx| {
            app.draw_ai_panel(ctx);
        });
        let mut texts = Vec::new();
        for clipped in &out.shapes {
            collect_texts(std::slice::from_ref(&clipped.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(
            joined.contains("确认调用外部 MCP 工具") || joined.contains("Confirm External MCP Tool"),
            "MCP confirmation card must show distinct MCP title, got:\n{joined}"
        );
        assert!(
            joined.contains("无法通过 CELLAN 撤销") || joined.contains("cannot be undone by CELLAN"),
            "MCP confirmation card must show non-undoable external warning, got:\n{joined}"
        );
        assert!(
            joined.contains("V-2026-001") && joined.contains("9800"),
            "MCP confirmation card must show pretty-printed JSON arguments, got:\n{joined}"
        );
    }

    #[test]
    fn quick_action_wire_override_never_triggers_pasted_paths_auto_mount_or_output_hijack() {
        let env = crate::test_env::TestEnv::new("ai_quick_action_no_pasted_paths");
        let work_dir = env.path("local_folder_should_not_mount");
        let export_dir = env.path("hijack_out_dir");
        std::fs::create_dir_all(&work_dir).unwrap();
        std::fs::create_dir_all(&export_dir).unwrap();

        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.cfg.base_url = "http://127.0.0.1:9/v1".to_owned();
        app.ai.cfg.model = "test-model".to_owned();
        app.ai.cfg.api_key = "test-key".to_owned();

        let wire_with_paths = format!(
            "工作簿摘录：\"{}\" 导出到 \"{}\"",
            work_dir.display(),
            export_dir.display()
        );
        app.start_ai_prompt_with_wire("解释公式".to_owned(), Some(wire_with_paths));
        app.reset_ai_runtime_session();

        assert!(
            app.ai.sandbox_mounts.is_empty(),
            "wire_override must NEVER silently mount local paths: {:?}",
            app.ai.sandbox_mounts
        );
        assert!(
            app.ai.sandbox_output_dir.is_none(),
            "wire_override must NEVER hijack /output dir: {:?}",
            app.ai.sandbox_output_dir
        );
    }

    #[test]
    fn h15_pending_images_bound_to_doc_cleared_on_tab_switch_and_never_stolen_by_quick_action() {
        let _env = crate::test_env::TestEnv::new("h15-pending-images-isolation");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.ai.cfg.base_url = "http://127.0.0.1:9/v1".to_owned();
        app.ai.cfg.model = "test-model".to_owned();
        app.ai.cfg.api_key = "test-key".to_owned();

        let sample_img = crate::ai_runtime::protocol::ImageAttachment {
            mime_type: "image/png".to_owned(),
            base64_data: "iVBORw0KGgo=".to_owned(),
            label: "doc_a_secret.png".to_owned(),
        };

        // 1) Even with NO active session (`had_active == false`), switching tabs clears pending_images!
        let doc_a = app.doc_uid;
        app.ai.push_pending_image(doc_a, sample_img.clone());
        assert_eq!(app.ai.pending_images.len(), 1);
        assert_eq!(app.ai.pending_images_doc_uid, Some(doc_a));
        app.on_doc_switch_clear_ai();
        assert!(
            app.ai.pending_images.is_empty(),
            "on_doc_switch_clear_ai must clear pending_images even when had_active == false"
        );
        assert_eq!(app.ai.pending_images_doc_uid, None);

        // 2) Even with an IDLE runtime session, switching tabs clears pending_images!
        app.ensure_ai_runtime_session();
        app.ai.busy = false;
        app.ai.push_pending_image(doc_a, sample_img.clone());
        app.on_doc_switch_clear_ai();
        assert!(
            app.ai.pending_images.is_empty(),
            "on_doc_switch_clear_ai must clear pending_images even when ai_session_is_idle()"
        );

        // 3) Doc UID mismatch sync clears staged images even without explicit on_doc_switch_clear_ai.
        app.ai.push_pending_image(doc_a, sample_img.clone());
        app.ai.sync_sandbox_mounts_for_doc(doc_a + 999);
        assert!(app.ai.pending_images.is_empty());

        // 4) Right-click invoke_ai_quick_action must NEVER steal or upload composer pending_images!
        app.reset_ai_runtime_session();
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(10.0),
                formula: Some("=5+5".into()),
            },
        );
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.ai.push_pending_image(app.doc_uid, sample_img);
        app.invoke_ai_quick_action(crate::ai_quick_actions::AiQuickKind::ExplainOrFixFormula);
        assert_eq!(
            app.ai.pending_images.len(),
            1,
            "invoke_ai_quick_action must leave unrelated composer pending_images untouched"
        );
        app.reset_ai_runtime_session();
    }

    #[test]
    fn second_vision_image_pick_keeps_the_first_load() {
        let env = crate::test_env::TestEnv::new("vision-second-pick");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        let doc = app.doc_uid;
        let [first, second] = ["first.png", "second.png"].map(|name| {
            let path = env.path(name);
            image::DynamicImage::ImageRgba8(image::RgbaImage::new(16, 16))
                .save_with_format(&path, image::ImageFormat::Png)
                .unwrap();
            path
        });
        app.ai.start_vision_image_file_load(doc, first, Some(ctx.clone()));
        for clipboard in [false, true] {
            if clipboard {
                app.ai.start_vision_clipboard_load(doc, Some(ctx.clone()));
            } else {
                app.ai.start_vision_image_file_load(doc, second.clone(), Some(ctx.clone()));
            }
            let load = app.ai.pending_image_load.as_ref().unwrap();
            assert_eq!(load.label, "first.png");
            assert!(!load.cancel.is_cancelled());
        }
        for (count, label) in [(1, "first.png"), (2, "second.png")] {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while app.ai.pending_image_load.is_some() {
                assert!(std::time::Instant::now() < deadline, "image load timed out");
                app.ai.poll_pending_vision_image_load(doc, &ctx);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert_eq!(app.ai.pending_images.len(), count);
            assert_eq!(app.ai.pending_images[count - 1].label, label);
            if count == 1 {
                app.ai.start_vision_image_file_load(doc, second.clone(), Some(ctx.clone()));
            }
        }
    }

    #[test]
    fn m19_busy_quick_action_preserves_draft_and_vision_image_loads_off_ui_thread() {
        let env = crate::test_env::TestEnv::new("m19-busy-draft-and-async-vision-load");
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.wb.sheets[0].set(
            0,
            0,
            sheetcore::model::Cell {
                value: sheetcore::model::Value::Number(42.0),
                formula: Some("=21*2".into()),
            },
        );

        // 1) Auto-submit quick action while busy MUST NOT overwrite user's draft with raw wire_text.
        app.ai.busy = true;
        app.ai.draft = "用户正在编写的草稿".to_owned();
        app.invoke_ai_quick_action(crate::ai_quick_actions::AiQuickKind::ExplainOrFixFormula);
        assert_eq!(
            app.ai.draft, "用户正在编写的草稿",
            "busy auto_submit quick action must not clobber self.ai.draft"
        );
        assert!(
            app.ai.status_hint.contains("正在处理") || app.ai.status_hint.contains("busy"),
            "busy quick action must notify via status_hint: {}",
            app.ai.status_hint
        );
        app.ai.busy = false;

        // 2) Vision image file loading runs off the UI thread and cancels cleanly on tab switch.
        let img = image::RgbaImage::from_pixel(64, 48, image::Rgba([20, 80, 160, 255]));
        let img_path = env.path("vision_attach.png");
        image::DynamicImage::ImageRgba8(img)
            .save_with_format(&img_path, image::ImageFormat::Png)
            .unwrap();

        let doc_a = app.doc_uid;
        app.ai
            .start_vision_image_file_load(doc_a, img_path.clone(), Some(ctx.clone()));
        assert!(
            app.ai.pending_image_load.is_some(),
            "start_vision_image_file_load must spawn background load instead of blocking UI thread"
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.ai.pending_image_load.is_some() {
            assert!(std::time::Instant::now() < deadline, "async vision image load timed out");
            app.ai.poll_pending_vision_image_load(doc_a, &ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert_eq!(app.ai.pending_images.len(), 1);
        assert_eq!(app.ai.pending_images_doc_uid, Some(doc_a));
        assert_eq!(app.ai.pending_images[0].label, "vision_attach.png");

        // Switching docs while a load is in flight drops/cancels it so it never lands on doc B.
        app.ai.clear_pending_images();
        app.ai
            .start_vision_image_file_load(doc_a, img_path, Some(ctx.clone()));
        assert!(app.ai.pending_image_load.is_some());
        app.ai.poll_pending_vision_image_load(doc_a + 1, &ctx);
        assert!(app.ai.pending_image_load.is_none());
        assert!(app.ai.pending_images.is_empty());
    }
}

#[cfg(test)]
#[test]
fn preview_jump_replaces_reverse_selection_expanded_by_a_merge() {
    use crate::ai_runtime::protocol::{ApprovalRequest, RiskLevel};
    use sheetcore::{Cell, Value, xlsx};

    fn locate(s: &egui::Shape, clip: egui::Rect) -> Option<egui::Pos2> {
        match s {
            egui::Shape::Text(t) if ["定位预览", "Preview"].contains(&t.galley.text())
                && clip.intersects(t.visual_bounding_rect()) => Some(t.visual_bounding_rect().center()),
            egui::Shape::Vec(parts) => parts.iter().find_map(|s| locate(s, clip)),
            _ => None,
        }
    }

    let env = crate::test_env::TestEnv::new("preview-merge-jump");
    env.sc("SC_AUTO_SHARE", "0");
    for row in [5u32, 1] {
        let ctx = egui::Context::default();
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.app.autosave = false;
        app.app.prefs.autorecover = false;
        app.app.prefs.local_history = false;
        app.app.prefs.backup_enabled = false;
        app.doc.collab.auto_share = false;
        let sh = app.wb.sheet_mut(0);
        for (r, c, value) in [(0, 0, 42.), (1, 1, 110.), (2, 2, 650.), (5, 1, 327.)] {
            sh.set(r, c, Cell { value: Value::Number(value), formula: None });
        }
        sh.merges.push((0, 1, 0, 3));
        assert!(app.apply_selection_span((2, 2), (0, 0), false));
        assert_eq!(app.sel_rects(), vec![(0, 0, 2, 3)]);
        // Isolated in-memory confirmation card. No model, prompt or tool execution.
        app.ai.open = true;
        app.ai.bound_doc_uid = Some(app.doc_uid);
        app.ai.bound_session_key = Some(app.ai_session_binding_key());
        app.ai.busy = true;
        app.ai.confirmation_label = Some("更改一项数值".into());
        app.ai.pending_approval = Some(ApprovalRequest {
            approval_id: 11, turn_id: 3, call_id: "t".into(), tool_name: "set_cells".into(),
            risk: RiskLevel::ReversibleWrite, summary: "更改一项数值".into(),
            detail: None, suggested_session_rule: None, preview: None, captured_revision: None,
        });
        app.ai.pending_preview = Some(std::sync::Arc::new(AiPendingPreview {
            sheet_idx: 0, rects: vec![(row, 1, row, 1)],
            cells: vec![(row, 1, app.wb.display_cell(0, row, 1), "200".into())],
        }));
        assert!(app.ai_session_matches_active_doc());
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1300., 900.));
        let frame = |a: &mut SheetApp, events| {
            ctx.run(egui::RawInput {
                screen_rect: Some(screen), events, ..Default::default()
            }, |ctx| a.draw_ai_panel(ctx))
        };
        for _ in 0..4 {
            let _ = frame(&mut app, vec![]);
        }
        let out = frame(&mut app, vec![]);
        let pos = out.shapes.iter().find_map(|s| locate(&s.shape, screen.intersect(s.clip_rect)))
            .expect("preview button on the approval card");
        let _ = frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = frame(&mut app, vec![egui::Event::PointerMoved(pos), egui::Event::PointerButton {
                pos, pressed, button: egui::PointerButton::Primary, modifiers: egui::Modifiers::NONE,
            }]);
        }
        assert_eq!((app.sel, app.sel_end), ((row, 1), (row, 1)));
        assert_eq!(app.sel_rects(), vec![(row, 1, row, 1)]);
        assert_eq!(app.undo.depth(), (0, 0));
        let values = |w: &sheetcore::Workbook| [(0, 0), (1, 1), (2, 2), (5, 1)]
            .map(|(r, c)| w.sheet(0).value(r, c));
        let before = [42., 110., 650., 327.].map(Value::Number);
        assert_eq!(values(&app.wb), before);
        app.stop_ai_generation();
        assert!(!app.ai.busy);
        app.ribbon_action("ClearValues", &ctx);
        let mut after = before.clone();
        after[if row == 1 { 1 } else { 3 }] = Value::Empty;
        assert_eq!(values(&app.wb), after);
        assert_eq!(app.undo.depth(), (1, 0));
        let file = env.path(&format!("preview-{row}.xlsx"));
        xlsx::save_atomic(&file, &app.wb).unwrap();
        assert_eq!(values(&xlsx::load(&file).unwrap()), after);
        assert!(app.apply_undo(false));
        assert_eq!(values(&app.wb), before);
    }
}

#[cfg(test)]
mod m5p2a_r;

#[cfg(test)]
mod m5p2b_jobs;

#[cfg(test)]
mod m5p2c_n919;

#[cfg(test)]
mod m5p2c_n957;

#[cfg(test)]
mod m5p2c_o_ai_mode;

#[cfg(test)]
mod m5p2c_n957_frame;

#[cfg(test)]
mod m5p2d_style_limit;

#[cfg(test)]
mod m5p3a_tests {
    use super::*;

    fn visible_ai_texts(app: &mut SheetApp, ctx: &egui::Context) -> Vec<String> {
        fn scan(shape: &egui::epaint::Shape, clip: Rect, out: &mut Vec<String>) {
            match shape {
                egui::epaint::Shape::Text(t) => {
                    if t.visual_bounding_rect().intersects(clip) {
                        out.push(t.galley.text().to_owned());
                    }
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        scan(s, clip, out);
                    }
                }
                _ => {}
            }
        }
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1640.0, 1050.0));
        app.ai.scroll_bottom = true;
        let mut last = Vec::new();
        for _ in 0..4 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| app.draw_ai_panel(ctx),
            );
            last.clear();
            for cs in &out.shapes {
                scan(&cs.shape, screen.intersect(cs.clip_rect), &mut last);
            }
        }
        last
    }

    #[test]
    fn m5p3a_965_ai_undo_button_hidden_after_ctrl_z_empties_stack() {
        let _env = crate::test_env::TestEnv::new("m5p3a-965-ai-undo-empty");
        crate::i18n::sync_current_lang(crate::i18n::AppLang::ZhCn);
        let ctx = egui::Context::default();
        crate::install_fonts(&ctx);
        let mut app = SheetApp::new_with_context(&ctx, None);
        app.workspace.has_open_workbook = true;
        app.workspace.show_start = false;
        app.app.autosave = false;
        app.doc.collab.auto_share = false;
        app.ai.open = true;
        app.ai.bound_doc_uid = Some(app.doc_uid);

        app.ai.messages.push(AiMessage {
            role: AiRole::User,
            content: "在 A1 填入 5".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });
        app.ai.messages.push(AiMessage {
            role: AiRole::Assistant,
            content: "已在 A1 填入 5。".into(),
            reasoning: String::new(),
            reasoning_open: false,
            tool_logs: Vec::new(),
            timeline: Vec::new(),
            error: None,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
        });

        let tool = ToolCallSpec {
            name: "set_cells".into(),
            arguments: json!({"edits": [{"cell": "A1", "value": 5}]}),
        };
        assert_eq!(app.undo.top_undo_id(), None);
        let AiToolOutput::Ready(_, res) = app.execute_ai_tool(&tool, &ctx) else {
            panic!("expected immediate tool execution");
        };
        assert_eq!(res["ok"], true);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(5.0));
        // Entry IDs are process-wide. This turn must own exactly the new entry.
        let edit_id = app.undo.top_undo_id().expect("AI edit should record an undo entry");
        assert_eq!(app.ai.messages[1].undo_ids, vec![edit_id]);
        assert!(app.undo.can_undo());

        // 1. Immediately after AI edit, the turn-undo button is shown.
        let texts_after_ai = visible_ai_texts(&mut app, &ctx);
        assert!(
            texts_after_ai.iter().any(|t| t == "撤销本轮表格编辑"),
            "AI undo button should be visible immediately after AI edit: {texts_after_ai:?}"
        );

        // 2. Normal Ctrl+Z empties the undo stack: the AI turn-undo button must NOT stay rendered.
        app.do_undo(false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Empty);
        assert!(!app.undo.can_undo());
        let texts_after_undo = visible_ai_texts(&mut app, &ctx);
        assert!(
            !texts_after_undo.iter().any(|t| t == "撤销本轮表格编辑"),
            "AI undo button must be hidden after Ctrl+Z empties the undo stack: {texts_after_undo:?}"
        );

        // 3. Normal Ctrl+Y redo restores the AI edit on the undo stack: button becomes available again.
        app.do_undo(true);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(5.0));
        assert!(app.undo.can_group_undo(&app.ai.messages[1].undo_ids));
        let texts_after_redo = visible_ai_texts(&mut app, &ctx);
        assert!(
            texts_after_redo.iter().any(|t| t == "撤销本轮表格编辑"),
            "AI undo button should return after Ctrl+Y redo: {texts_after_redo:?}"
        );

        // 4. Independent non-overlapping manual edit on B1 keeps grouped undo available.
        app.sel = (0, 1);
        app.sel_end = (0, 1);
        app.begin_edit(Some("200".into()));
        assert!(app.commit_edit(None));
        assert!(app.undo.can_group_undo(&app.ai.messages[1].undo_ids));
        let texts_after_disjoint = visible_ai_texts(&mut app, &ctx);
        assert!(
            texts_after_disjoint.iter().any(|t| t == "撤销本轮表格编辑"),
            "AI undo button should stay available after non-overlapping B1 edit: {texts_after_disjoint:?}"
        );

        // 5. Overlapping manual edit on A1 blocks grouped undo: button must hide.
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.begin_edit(Some("999".into()));
        assert!(app.commit_edit(None));
        assert!(!app.undo.can_group_undo(&app.ai.messages[1].undo_ids));
        let texts_after_overlap = visible_ai_texts(&mut app, &ctx);
        assert!(
            !texts_after_overlap.iter().any(|t| t == "撤销本轮表格编辑"),
            "AI undo button must hide after overlapping edit on A1: {texts_after_overlap:?}"
        );
    }
}
