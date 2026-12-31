#![cfg(test)]
//! Natural-language evaluation with synthetic files, the real agent loop,
//! confirmation flow, Monty worker and freshly reopened Excel exports.
//! Running the normal suite never calls a user-supplied model service.
use super::*;
use crate::test_env::TestEnv;
use ruff_python_ast::{Expr, Stmt};
use crate::ai_runtime::{protocol::AgentItem, provider::eval_meter};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::sync::{
    Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

#[derive(Default)]
pub(super) struct Request {
    tokens: Option<u64>,
    request_bytes: usize,
    response_bytes: usize,
    provider_ms: u128,
    first_delta_ms: Option<u128>,
    input_tokens: Option<u64>,
    cached_input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    retry: bool,
    compaction: bool,
    tool_results: usize,
    repair: Option<&'static str>,
    proof: Option<JsonValue>,
    tool_error: bool,
    error_code: Option<String>,
}
type Meter = Arc<Mutex<Vec<Request>>>;

static SEQ: AtomicUsize = AtomicUsize::new(0);

fn repair_category(text: &str) -> Option<&'static str> {
    if !text.starts_with("[工具调用格式纠偏]")
        && !text.starts_with("[程序提示] 上一轮工具调用解析失败")
    {
        return None;
    }
    Some(if text.contains("单独提交") {
        "batch"
    } else if text.contains("本轮任务不符") {
        "unexpected_operation"
    } else if text.contains("folder") || text.contains("表头") || text.contains("来源") {
        "sources"
    } else if text.contains("report") {
        "report"
    } else {
        "invalid_call"
    })
}

impl Request {
    fn observe_result(&mut self, ok: bool, data: &JsonValue) {
        self.tool_results += 1;
        if !ok || data["ok"] == false {
            self.tool_error = true;
            self.error_code = data["error_code"]
                .as_str()
                .filter(|s| {
                    s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                })
                .map(str::to_owned);
        }
        if self.proof.is_none() {
            self.proof = data
                .get("ledger_check")
                .or_else(|| data.get("combine_check"))
                .cloned();
        }
    }

    fn from_attempt(
        attempt: eval_meter::Sample,
        items: &[AgentItem],
        seen: &mut std::collections::HashSet<u64>,
    ) -> Self {
        let mut sample = Self {
            tokens: attempt.usage.map(|u| u.total_tokens),
            input_tokens: attempt.usage.map(|u| u.input_tokens),
            cached_input_tokens: attempt.usage.map(|u| u.cached_input_tokens),
            output_tokens: attempt.usage.map(|u| u.output_tokens),
            request_bytes: attempt.request_bytes,
            response_bytes: attempt.response_bytes,
            provider_ms: attempt.elapsed_ms,
            first_delta_ms: attempt.first_delta_ms,
            retry: attempt.retry,
            compaction: attempt.compaction,
            ..Self::default()
        };
        // A repair-only round can append an environment item without an
        // assistant message. Each tool result still belongs to one request.
        for item in items.iter().rev() {
            match item {
                AgentItem::EnvironmentContext { id, content, .. } => {
                    if let Some(category) = repair_category(content)
                        && seen.insert(*id)
                    {
                        sample.repair = Some(category);
                    }
                }
                AgentItem::ToolOutput { id, ok, output, .. } => {
                    if seen.insert(*id) {
                        sample.observe_result(*ok, output);
                    }
                }
                _ => break,
            }
        }
        sample
    }

    fn metrics(&self) -> JsonValue {
        json!({
            "request_bytes":self.request_bytes, "response_bytes":self.response_bytes,
            "elapsed_ms":self.provider_ms, "first_delta_ms":self.first_delta_ms,
            "input_tokens":self.input_tokens, "cached_input_tokens":self.cached_input_tokens,
            "output_tokens":self.output_tokens, "tokens":self.tokens,
            "retry":self.retry, "compaction":self.compaction,
            "tool_results":self.tool_results, "tool_error":self.tool_error,
            "repair":self.repair,
        })
    }
}

// Independent loopback check using the actual request received by the server.
fn observations(messages: &[JsonValue]) -> Request {
    let mut sample = Request::default();
    for msg in messages.iter().rev() {
        if msg["role"] == "user"
            && let Some(text) = msg["content"].as_str()
        {
            if text.trim_start().starts_with("<environment_context>") {
                continue;
            }
            sample.repair = repair_category(text);
            break;
        }
        if msg["role"] != "tool" {
            break;
        }
        let output = msg["content"]
            .as_str()
            .and_then(|s| serde_json::from_str::<JsonValue>(s).ok())
            .unwrap_or_default();
        sample.observe_result(true, &output);
    }
    sample
}

fn total_tokens(samples: &[Request]) -> Option<u64> {
    if samples.is_empty() {
        return None;
    }
    samples
        .iter()
        .try_fold(0u64, |sum, s| sum.checked_add(s.tokens?))
}

mod cases;
mod comparison;
use cases::{Question, Suite};

// The model may inspect several files, format JSON, or use intermediate
// variables. Require a known host operation and check nested calls too.
// JobPolicy independently checks every concrete call inside the bridge.
fn approved(code: &str) -> bool {
    use ruff_python_ast::visitor::{self, Visitor};
    #[derive(Default)]
    struct Check {
        host: bool,
        refused: bool,
        bound: std::collections::BTreeSet<String>,
    }
    impl<'a> Visitor<'a> for Check {
        fn visit_stmt(&mut self, stmt: &'a Stmt) {
            match stmt {
                Stmt::Import(i) => {
                    self.refused |= i
                        .names
                        .iter()
                        .any(|n| !matches!(n.name.as_str(), "os" | "json" | "csv" | "re"));
                }
                Stmt::Assign(s) => {
                    for target in &s.targets {
                        if let Expr::Name(n) = target {
                            self.bound.insert(n.id.to_string());
                        }
                    }
                }
                Stmt::Expr(_)
                | Stmt::For(_)
                | Stmt::If(_)
                | Stmt::Pass(_)
                | Stmt::Try(_)
                | Stmt::Continue(_)
                | Stmt::Break(_) => {}
                _ => self.refused = true,
            }
            visitor::walk_stmt(self, stmt);
        }
        fn visit_expr(&mut self, expr: &'a Expr) {
            if let Expr::Call(c) = expr {
                match &*c.func {
                    Expr::Name(n) => match n.id.as_str() {
                        "list_files" | "list_files_page" | "read_table" | "read_text"
                        | "analyze_tables" | "verify_files" => self.host = true,
                        "reconcile_ledgers" | "combine_tables" => {
                            self.host = true;
                            let pos = if n.id.as_str() == "combine_tables" {
                                1
                            } else {
                                3
                            };
                            let args = &c.arguments;
                            let valid = |e: &Expr| {
                                matches!(e, Expr::NoneLiteral(_))
                                    || matches!(e,Expr::StringLiteral(s) if s.value.to_string()=="result.xlsx")
                            };
                            self.refused |= args.args.get(pos).is_some_and(|e| !valid(e))
                                || args.args.iter().any(|e| matches!(e, Expr::Starred(_)) ||
                                    matches!(e,Expr::Name(id) if !self.bound.contains(id.id.as_str())))
                                || args.keywords.iter().any(|k| k.arg.as_ref().is_none_or(|a| a.as_str() == "report" && !valid(&k.value)));
                        }
                        "print" | "len" | "str" | "int" | "float" | "bool" | "list" | "dict"
                        | "sorted" | "enumerate" | "range" | "zip" | "min" | "max" | "sum"
                        | "isinstance" | "type" => {}
                        _ => self.refused = true,
                    },
                    Expr::Attribute(a)
                        if matches!(
                            a.attr.as_str(),
                            "get"
                                | "items"
                                | "keys"
                                | "values"
                                | "dumps"
                                | "loads"
                                | "append"
                                | "lower"
                                | "strip"
                                | "split"
                                | "endswith"
                                | "startswith"
                                | "join"
                                | "basename"
                                | "dirname"
                                | "listdir"
                                | "isdir"
                                | "isfile"
                        ) => {}
                    _ => self.refused = true,
                }
            }
            visitor::walk_expr(self, expr);
        }
    }
    let Ok(parsed) = ruff_python_parser::parse_module(code) else {
        return false;
    };
    let mut check = Check::default();
    for stmt in &parsed.syntax().body {
        check.visit_stmt(stmt);
    }
    check.host && !check.refused
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BalanceField {
    Outstanding,
    Unallocated,
}

const BALANCE_FIELD_LABELS: &[(&str, BalanceField)] = &[
    // Longest-first so compound labels match atomically before shorter prefixes.
    ("无法匹配的流水", BalanceField::Unallocated),
    ("无法匹配流水", BalanceField::Unallocated),
    ("未分配回款", BalanceField::Unallocated),
    ("未分配金额", BalanceField::Unallocated),
    ("未匹配流水", BalanceField::Unallocated),
    ("未匹配回款", BalanceField::Unallocated),
    ("未匹配金额", BalanceField::Unallocated),
    ("unallocated", BalanceField::Unallocated),
    ("outstanding", BalanceField::Outstanding),
    ("未收齐金额", BalanceField::Outstanding),
    ("unmatched", BalanceField::Unallocated),
    ("未清余额", BalanceField::Outstanding),
    ("未收余额", BalanceField::Outstanding),
    ("应收余额", BalanceField::Outstanding),
    ("金额差异", BalanceField::Outstanding),
    ("无法匹配", BalanceField::Unallocated),
    ("unpaid", BalanceField::Outstanding),
    ("未分配", BalanceField::Unallocated),
    ("未匹配", BalanceField::Unallocated),
    ("未收齐", BalanceField::Outstanding),
    ("未收款", BalanceField::Outstanding),
    ("未回款", BalanceField::Outstanding),
    ("未结清", BalanceField::Outstanding),
    ("尚欠", BalanceField::Outstanding),
    ("欠款", BalanceField::Outstanding),
    ("差额", BalanceField::Outstanding),
    ("差异", BalanceField::Outstanding),
];

fn match_balance_label_at(content: &str, pos: usize) -> Option<(usize, BalanceField)> {
    let tail = &content[pos..];
    let prev = content[..pos].chars().next_back();
    for &(label, field) in BALANCE_FIELD_LABELS {
        if label.is_ascii() {
            if prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                continue;
            }
            if tail.len() >= label.len()
                && tail.is_char_boundary(label.len())
                && tail[..label.len()].eq_ignore_ascii_case(label)
            {
                let next = tail[label.len()..].chars().next();
                if next.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_') {
                    return Some((pos + label.len(), field));
                }
            }
        } else if tail.starts_with(label) {
            return Some((pos + label.len(), field));
        }
    }
    None
}

fn find_balance_anchors(content: &str) -> Vec<(usize, usize, BalanceField)> {
    let mut anchors = Vec::new();
    let mut skip_until = 0usize;
    for (pos, _) in content.char_indices() {
        if pos < skip_until {
            continue;
        }
        if let Some((end, field)) = match_balance_label_at(content, pos) {
            anchors.push((pos, end, field));
            skip_until = end;
        }
    }
    anchors
}

enum ParsedAmount {
    ExactCents(i64),
    InvalidPrecision,
}

fn parse_exact_cents(raw: &str) -> Option<ParsedAmount> {
    let (neg, body) = if let Some(rest) = raw.strip_prefix('-') {
        (true, rest)
    } else if let Some(rest) = raw.strip_prefix('+') {
        (false, rest)
    } else {
        (false, raw)
    };
    let cleaned: String = body.chars().filter(|&c| c != ',').collect();
    let (int_part, frac_part) = match cleaned.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (cleaned.as_str(), None),
    };
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Leading-zero multi-digit numbers like `002` or `0070.00` are codes, not currency amounts.
    if int_part.len() > 1 && int_part.starts_with('0') {
        return None;
    }
    let int_val = int_part.parse::<i64>().ok()?;
    let frac_cents = match frac_part {
        None => 0i64,
        Some(f) => {
            if f.is_empty() || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let trimmed = f.trim_end_matches('0');
            match trimmed.len() {
                0 => 0,
                1 => i64::from(trimmed.as_bytes()[0] - b'0') * 10,
                2 => trimmed.parse::<i64>().ok()?,
                _ => return Some(ParsedAmount::InvalidPrecision),
            }
        }
    };
    let total = int_val.checked_mul(100)?.checked_add(frac_cents)?;
    let signed = if neg { total.checked_neg()? } else { total };
    Some(ParsedAmount::ExactCents(signed))
}

fn is_currency_suffix(tail: &str) -> bool {
    for code in ["CNY", "RMB", "USD", "EUR", "HKD", "JPY"] {
        if tail.len() >= code.len()
            && tail.is_char_boundary(code.len())
            && tail[..code.len()].eq_ignore_ascii_case(code)
        {
            let next = tail[code.len()..].chars().next();
            if next.is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_') {
                return true;
            }
        }
    }
    false
}

fn extract_first_scoped_amount(scope: &str) -> Option<ParsedAmount> {
    // Stop before unrelated receivable/paid labels so e.g. `应收 90` does not bind to a header label.
    let mut limit = scope.len();
    for stopper in ["含税应收", "含税实收", "应收", "实收", "已收"] {
        if let Some(idx) = scope.find(stopper) {
            limit = limit.min(idx);
        }
    }
    let scope = &scope[..limit];
    let bytes = scope.as_bytes();
    let mut skip_until = 0usize;
    for (pos, ch) in scope.char_indices() {
        if pos < skip_until {
            continue;
        }
        let starts_digit = ch.is_ascii_digit();
        let starts_signed = (ch == '-' || ch == '+')
            && bytes.get(pos + 1).is_some_and(u8::is_ascii_digit)
            && scope[..pos]
                .chars()
                .next_back()
                .is_none_or(|p| !p.is_ascii_digit());
        if !starts_digit && !starts_signed {
            continue;
        }
        let prev = scope[..pos].chars().next_back();
        if prev.is_some_and(|p| p.is_ascii_alphanumeric() || p == '_' || p == '.') {
            continue;
        }
        let mut end = pos;
        if bytes[end] == b'-' || bytes[end] == b'+' {
            end += 1;
        }
        loop {
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
            if end + 4 <= bytes.len()
                && bytes[end] == b','
                && bytes[end + 1].is_ascii_digit()
                && bytes[end + 2].is_ascii_digit()
                && bytes[end + 3].is_ascii_digit()
                && !bytes.get(end + 4).is_some_and(u8::is_ascii_digit)
            {
                end += 4;
            } else {
                break;
            }
        }
        if end + 1 < bytes.len() && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
            end += 1;
            while end < bytes.len() && bytes[end].is_ascii_digit() {
                end += 1;
            }
        }
        if end + 1 < bytes.len() && bytes[end] == b'.' && bytes[end + 1].is_ascii_digit() {
            while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b'.') {
                end += 1;
            }
            skip_until = end;
            continue;
        }
        skip_until = end;
        let after_raw = &scope[end..];
        if let Some(next_ch) = after_raw.chars().next() {
            if next_ch == '%' || next_ch == '_' || next_ch.is_ascii_digit() {
                continue;
            }
            if next_ch.is_ascii_alphabetic() && !is_currency_suffix(after_raw) {
                continue;
            }
        }
        let after_trimmed = after_raw.trim_start();
        if ["笔", "条", "个", "家", "行", "件", "张", "项", "份", "次"]
            .iter()
            .any(|unit| after_trimmed.starts_with(unit))
        {
            continue;
        }
        let before_trimmed = scope[..pos].trim_end_matches(|c: char| {
            c.is_whitespace() || matches!(c, ':' | '：' | '#' | '（' | '(' | '「' | '【')
        });
        if [
            "订单号",
            "订单编号",
            "订单",
            "单号",
            "编号",
            "流水号",
            "流水",
            "行号",
            "第",
            "ID",
            "id",
            "No",
            "no",
            "NO",
        ]
        .iter()
        .any(|prefix| before_trimmed.ends_with(prefix))
        {
            continue;
        }
        if let Some(parsed) = parse_exact_cents(&scope[pos..end]) {
            return Some(parsed);
        }
    }
    None
}

fn summary_matches_expected_balances(
    content: &str,
    expected_outstanding_cents: i64,
    expected_unallocated_cents: i64,
) -> bool {
    let anchors = find_balance_anchors(content);
    let mut outstanding_ok = false;
    let mut unallocated_ok = false;
    let distinct = expected_outstanding_cents != expected_unallocated_cents;
    for (idx, &(_, end, field)) in anchors.iter().enumerate() {
        let next_start = anchors
            .get(idx + 1)
            .map_or(content.len(), |&(start, _, _)| start);
        let Some(amount) = extract_first_scoped_amount(&content[end..next_start]) else {
            continue;
        };
        match (field, amount) {
            (BalanceField::Outstanding, ParsedAmount::ExactCents(cents)) => {
                if distinct && cents == expected_unallocated_cents {
                    return false;
                }
                if cents == expected_outstanding_cents {
                    outstanding_ok = true;
                }
            }
            (BalanceField::Unallocated, ParsedAmount::ExactCents(cents)) => {
                if distinct && cents == expected_outstanding_cents {
                    return false;
                }
                if cents == expected_unallocated_cents {
                    unallocated_ok = true;
                }
            }
            (_, ParsedAmount::InvalidPrecision) => {}
        }
    }
    outstanding_ok && unallocated_ok
}

fn format_balance_summary_from_proof(proof: Option<&JsonValue>) -> String {
    let Some(balances) = proof.and_then(|p| p["balances"].as_array()) else {
        return "请查看本次核对结果。".into();
    };
    let mut parts = Vec::new();
    for entry in balances {
        let Some(arr) = entry.as_array() else {
            continue;
        };
        if let (Some(code), Some(outstanding), Some(unallocated)) = (
            arr.first().and_then(JsonValue::as_str),
            arr.get(1).and_then(JsonValue::as_i64),
            arr.get(2).and_then(JsonValue::as_i64),
        ) {
            parts.push(format!(
                "{code} 未收齐 {:.2}，未分配回款 {:.2}",
                outstanding as f64 / 100.0,
                unallocated as f64 / 100.0
            ));
        }
    }
    if parts.is_empty() {
        "请查看本次核对结果。".into()
    } else {
        format!("请查看本次核对结果（{}）。", parts.join("；"))
    }
}

fn replay(mut stream: TcpStream, q: Question, index: usize, meter: &Meter) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut input = BufReader::new(&stream);
    let mut len = None;
    loop {
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        if line == "\r\n" {
            break;
        }
        if let Some((header, value)) = line.split_once(':')
            && header.eq_ignore_ascii_case("content-length")
        {
            len = value.trim().parse::<usize>().ok();
        }
    }
    let mut request = vec![
        0u8;
        len.filter(|n| *n <= 4 * 1024 * 1024)
            .ok_or(std::io::ErrorKind::InvalidData)?
    ];
    input.read_exact(&mut request)?;
    let data: JsonValue = serde_json::from_slice(&request)?;
    let Some(messages) = data["messages"].as_array() else {
        return Err(std::io::ErrorKind::InvalidData.into());
    };
    let prompt_matched = messages.iter().any(|m| {
        m["role"] == "user"
            && m["content"].as_str().is_some_and(|c| {
                c == q.prompt() || c.starts_with(&format!("{}\n[附件:", q.prompt()))
            })
    });
    if data["stream_options"]["include_usage"] != true || !prompt_matched {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut sample = observations(messages);
    sample.request_bytes = request.len();
    sample.tokens = Some(30);
    let proof_for_reply = sample.proof.clone();
    meter.lock().unwrap().push(sample);

    let event = match q.replay(index) {
        Some(code) => {
            let offered = |name: &str| {
                data["tools"]
                    .as_array()
                    .is_some_and(|tools| tools.iter().any(|tool| tool["function"]["name"] == name))
            };
            if !offered("run_python") {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            let args = json!({
                "summary": "核对来源与交付",
                "allow_workbook_writes": false,
                "allow_disk_exports": true,
                "code": code
            });
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("call_{index}"),"type":"function",
            "function":{"name":"run_python","arguments":args.to_string()}}]},"finish_reason":"tool_calls"}]})
        }
        None => {
            let reply = if q == Question::Installments {
                format_balance_summary_from_proof(proof_for_reply.as_ref())
            } else {
                "请查看本次核对结果。".into()
            };
            json!({"choices":[{"delta":{"content":reply},"finish_reason":"stop"}]})
        }
    };
    let usage =
        json!({"choices":[],"usage":{"prompt_tokens":25,"completion_tokens":5,"total_tokens":30}});
    let head = format!("data: {event}\n\n");
    let tail = format!("data: {usage}\n\ndata: [DONE]\n\n");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{head}",
        head.len() + tail.len()
    )?;
    stream.flush()?;
    std::thread::sleep(Duration::from_millis(15));
    stream.write_all(tail.as_bytes())
}

fn score(
    last: Option<&AiMessage>,
    has_edits: bool,
    out: &Path,
    q: Question,
    requests: &[Request],
) -> Result<(), &'static str> {
    let last = last.ok_or("no_response")?;
    if last.error.is_some() || last.content.trim().is_empty() {
        return Err("model_or_transport");
    }
    if !last.undo_ids.is_empty() || has_edits {
        return Err("unexpected_edit");
    }
    let [file] = last.exported_files.as_slice() else {
        return Err("wrong_output_count");
    };
    if file.virtual_path != "/output/result.xlsx"
        || std::fs::read_dir(out).map_or(0, Iterator::count) != 1
    {
        return Err("wrong_output_path");
    }
    let attempt = requests
        .iter()
        .rev()
        .find(|r| r.proof.is_some() || r.tool_error)
        .ok_or("missing_receipt")?;
    if attempt.tool_error {
        return Err("unresolved_tool_error");
    }
    let proof = attempt.proof.as_ref().ok_or("missing_receipt")?;
    let book = sheetcore::xlsx::load(&out.join("result.xlsx")).map_err(|_| "unreadable_report")?;
    if !q.verify(&book, proof) {
        return Err("incorrect_report");
    }
    if let Some((outstanding_cents, unallocated_cents)) = q.expected_summary_balances()
        && !summary_matches_expected_balances(&last.content, outstanding_cents, unallocated_cents)
    {
        return Err("missing_balance_summary");
    }
    Ok(())
}

#[cfg(test)]
fn evaluate(q: Question, live: Option<&AiConfig>) -> JsonValue {
    let env = TestEnv::new("model-eval");
    let ctx = egui::Context::default();
    let mut app = SheetApp::new_with_context(&ctx, None);
    let listener = if let Some(cfg) = live {
        app.ai.cfg = cfg.clone();
        None
    } else {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        app.ai.cfg = AiConfig {
            base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
            model: "offline-replay".into(),
            wire_api: crate::ai_runtime::protocol::WireApi::ChatCompletions,
            enable_rollout: false,
            ..Default::default()
        };
        Some(listener)
    };
    let root = env.path("inputs");
    let out = env.path("reports");
    for (file, data) in q.files() {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, format!("\u{feff}{data}")).unwrap();
    }
    app.ai.add_sandbox_mount(app.doc_uid, root);
    app.ai.sandbox_output_dir = Some(out.clone());
    let id = format!("model-eval-{}", SEQ.fetch_add(1, Ordering::Relaxed));
    app.ai.cfg.provider_id = id.clone();
    app.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    app.ai.cfg.confirm_blank_writes = true;
    app.ai.cfg.enable_rollout = false;
    let meter = Meter::default();
    let replay_checks = Meter::default();
    let requests = Arc::clone(&meter);
    let seen = Mutex::new(std::collections::HashSet::new());
    let _subscription = eval_meter::subscribe(id, Arc::new(move |attempt, items| {
        let sample = Request::from_attempt(attempt, items, &mut seen.lock().unwrap());
        requests.lock().unwrap().push(sample);
    }));
    let timeout = Duration::from_secs(if live.is_some() { 180 } else { 30 });
    let started = Instant::now();
    app.start_ai_prompt(q.prompt().into());
    let mut index = 0;
    let mut approvals = 0;
    let mut failure = None;
    while app.ai.busy || app.ai.pending_approval.is_some() || app.ai.confirmation_label.is_some() {
        app.poll_ai(&ctx);
        if started.elapsed() > timeout || meter.lock().unwrap().len() > 10 || approvals > 12 {
            failure = Some("budget_or_timeout");
            break;
        }
        if app.ai.pending_approval.is_some() || app.ai.confirmation_label.is_some() {
            let is_python_approved = app
                .ai
                .pending_approval
                .as_ref()
                .is_some_and(|req| req.tool_name == "run_python")
                && app
                    .ai
                    .pending_python
                    .as_ref()
                    .is_some_and(|p| approved(&p.code));
            if !is_python_approved {
                failure = Some("outside_eval_scope");
                break;
            }
            approvals += 1;
            app.answer_ai_confirmation(true, &ctx);
        }
        if let Some(listener) = &listener {
            match listener.accept() {
                Ok((stream, _)) => {
                    if replay(stream, q, index, &replay_checks).is_err() {
                        failure = Some("invalid_local_request");
                        break;
                    }
                    index += 1;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => {
                    failure = Some("loopback_error");
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let elapsed_ms = started.elapsed().as_millis() as u64;
    if failure.is_some() {
        app.stop_ai_generation()
    }
    let requests = std::mem::take(&mut *meter.lock().unwrap());
    if live.is_none() && failure.is_none() {
        let received = replay_checks.lock().unwrap();
        assert_eq!(requests.len(), received.len(), "wire request count");
        for (sent, received) in requests.iter().zip(received.iter()) {
            assert_eq!(sent.request_bytes, received.request_bytes, "HTTP body length");
            assert_eq!(sent.tokens, received.tokens, "delayed usage trailer");
            assert_eq!(sent.tool_results, received.tool_results, "tool result count");
        }
    }
    if live.is_none()
        && failure.is_none()
        && let Some(expected_tokens) = total_tokens(&requests)
    {
        assert_eq!(
            app.ai.token_usage.total_tokens, expected_tokens,
            "ai_runtime token_usage must match provider usage for {}",
            q.id()
        );
    }
    let error = failure.or_else(|| {
        score(
            app.ai.messages.last(),
            app.undo.can_undo(),
            &out,
            q,
            &requests,
        )
        .err()
    });
    json!({"case":q.id(),"prompt":q.prompt(),"passed":error.is_none(),"error":error,
        "model_calls":requests.len(),"tokens":total_tokens(&requests),"elapsed_ms":elapsed_ms,
        "tool_results":requests.iter().map(|r|r.tool_results).sum::<usize>(),
        "request_bytes":requests.iter().map(|r|r.request_bytes).sum::<usize>(),
        "response_bytes":requests.iter().map(|r|r.response_bytes).sum::<usize>(),
        "provider_ms":requests.iter().map(|r|r.provider_ms).sum::<u128>(),
        "transport_retries":requests.iter().filter(|r|r.retry).count(),
        "compaction_requests":requests.iter().filter(|r|r.compaction).count(),
        "attempts":requests.iter().map(Request::metrics).collect::<Vec<_>>(),
        "planning_retries":requests.iter().filter_map(|r|r.repair).collect::<Vec<_>>(),
        "approved_scripts":approvals,"rounds_with_tool_errors":requests.iter().filter(|r|r.tool_error).count(),
        "tool_error_codes":requests.iter().filter_map(|r|r.error_code.as_ref()).collect::<Vec<_>>(),
        "exported_files":app.ai.messages.last().map_or(0,|m|m.exported_files.len())})
}

fn run_suite(live: Option<&AiConfig>) {
    let mode = if live.is_some() {
        "live"
    } else {
        "loopback_replay"
    };
    // A normal cargo test always exercises the entire corpus. Only a dedicated
    // script invocation can select a subset or supply a baseline file.
    let explicit =
        live.is_some() || std::env::var("CELLAN_EVAL_MODE").as_deref() == Ok("explicit_replay");
    let suite = if explicit {
        Suite::parse(&std::env::var("CELLAN_EVAL_SUITE").unwrap_or_else(|_| "all".into()))
            .expect("unknown evaluation suite")
    } else {
        Suite::All
    };
    let questions = suite.questions();
    let baseline = if explicit {
        std::env::var_os("CELLAN_EVAL_BASELINE_JSON").map(|path| {
            comparison::Baseline::load(Path::new(&path), mode, &questions)
                .expect("invalid baseline report")
        })
    } else {
        None
    };
    let samples: Vec<_> = questions.iter().map(|q| evaluate(*q, live)).collect();
    let passed = samples.iter().filter(|v| v["passed"] == true).count();
    let sum = |k: &str| {
        samples
            .iter()
            .try_fold(0u64, |sum, v| sum.checked_add(v[k].as_u64()?))
    };
    let report = json!({"schema_version":1, "suite":suite.name(),
        "mode":mode, "selected_cases":questions.iter().map(|q|q.id()).collect::<Vec<_>>(),
        "comparison":baseline.map(|old|old.compare(&samples)),
        "request_bytes":sum("request_bytes"),"tool_results":sum("tool_results"),
        "response_bytes":sum("response_bytes"),"provider_ms":sum("provider_ms"),
        "transport_retries":sum("transport_retries"),"compaction_requests":sum("compaction_requests"),
        "approved_scripts":sum("approved_scripts"),
        "token_source":if live.is_some(){"provider_usage_or_null"}else{"synthetic_usage"},
        "cases":samples.len(),"passed":passed,"failed":samples.len()-passed,
        "success_rate":passed as f64/samples.len() as f64,
        "error_rate":(samples.len()-passed) as f64/samples.len() as f64,
        "tokens":sum("tokens"),"model_calls":sum("model_calls"),"elapsed_ms":sum("elapsed_ms"),
        "samples":samples});
    println!("CELLAN_MODEL_EVAL={report}");
    assert_eq!(passed, samples.len(), "one or more evaluation cases failed");
    if live.is_none() {
        for (q, sample) in questions.iter().zip(&samples) {
            let calls = if *q == Question::Remap { 3 } else { 2 };
            assert_eq!(sample["model_calls"], calls);
            assert_eq!(sample["tokens"], calls * 30);
            assert_eq!(sample["tool_results"], calls - 1);
            assert_eq!(
                sample["rounds_with_tool_errors"],
                usize::from(*q == Question::Remap)
            );
        }
    }
}

#[test]
fn model_eval_wire_meter_counts_tool_only_repair_rounds_and_missing_usage() {
    let result = evaluate(Question::Remap, None);
    assert_eq!(result["passed"], true, "{result}");
    let calls = result["attempts"].as_array().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(result["tokens"], 90);
    assert_eq!(result["tool_results"], 2);
    assert_eq!(calls[1]["tool_error"], true);
    assert_eq!(calls[2]["tool_error"], false);
    for call in calls {
        assert!(call["request_bytes"].as_u64().unwrap() > 0);
        assert!(call["response_bytes"].as_u64().unwrap() > 0);
        assert!(call["first_delta_ms"].as_u64().unwrap() <= call["elapsed_ms"].as_u64().unwrap());
        assert_eq!(call["tokens"], 30);
        assert_eq!(call["input_tokens"], 25);
        assert_eq!(call["output_tokens"], 5);
        assert_eq!(call["retry"], false);
        assert_eq!(call["compaction"], false);
    }

    let items = [AgentItem::EnvironmentContext {
        id: 42,
        turn_id: 1,
        content: "[工具调用格式纠偏] 上一轮工具调用解析失败：缺少表头".into(),
        revision: None,
    }];
    let sample = || eval_meter::Sample {
        request_bytes: 200,
        response_bytes: 111,
        elapsed_ms: 9,
        first_delta_ms: Some(3),
        compaction: false,
        retry: false,
        usage: None,
    };
    let mut seen = std::collections::HashSet::new();
    let first = Request::from_attempt(sample(), &items, &mut seen);
    let next = Request::from_attempt(sample(), &items, &mut seen);
    assert_eq!(first.repair, Some("sources"));
    assert_eq!(next.repair, None);
    assert_eq!(total_tokens(&[first, next]), None);
}

#[test]
fn model_eval_observations_keep_only_the_latest_tool_batch() {
    let request = observations(&[
        json!({"role":"tool","content":"{\"ok\":false}"}),
        json!({"role":"assistant","content":""}),
        json!({"role":"tool","content":"{\"ok\":true,\"combine_check\":{\"rows\":9}}"}),
        json!({"role":"tool","content":"{\"ok\":true}"}),
    ]);
    assert_eq!(request.tool_results, 2);
    assert!(!request.tool_error);
    assert_eq!(request.proof.unwrap()["rows"], 9);
}

#[test]
fn model_eval_suite_selects_stable_comparable_cases() {
    let skills = crate::ai_runtime::skills::SkillRegistry::with_builtins();
    let core = Suite::Core.questions();
    let extended = Suite::Extended.questions();
    let all = Suite::All.questions();
    assert_eq!(
        core.iter().map(|q| q.id()).collect::<Vec<_>>(),
        ["consolidate", "installments", "grouped", "remap"]
    );
    assert_eq!(all.len(), core.len() + extended.len());
    assert!(extended.len() >= 4);
    let mut ids = std::collections::BTreeSet::new();
    for q in all {
        assert!(ids.insert(q.id()));
        assert!(!q.files().is_empty());
        assert!(q.prompt().contains("result.xlsx"));
        let first_code = q.replay(0).unwrap();
        assert!(approved(first_code), "{}", q.id());
        assert!(
            crate::ai_sandbox::runtime::compile_check(first_code).is_ok(),
            "{}",
            q.id()
        );
        if let Some(retry_code) = q.replay(1) {
            assert!(approved(retry_code), "{} retry", q.id());
            assert!(
                crate::ai_sandbox::runtime::compile_check(retry_code).is_ok(),
                "{} retry",
                q.id()
            );
        }
        assert!(
            skills.get(q.skill_id()).is_some(),
            "{} must map to a built-in progressive-disclosure skill",
            q.id()
        );
    }
    assert!(Suite::parse("unexpected").is_none());
    for suite in [Suite::Core, Suite::Extended, Suite::All] {
        assert!(Suite::parse(suite.name()) == Some(suite));
    }
}

#[test]
fn model_eval_business_cases_verify_delivery_and_usage() {
    run_suite(None)
}

#[test]
fn model_eval_rejects_unsafe_scripts_and_partial_usage() {
    for script in [
        "wb_set_cell(1,1,5)",
        "combine_tables([],'different.xlsx')",
        "reconcile_ledgers(a,b,report='result.xlsx')",
        "combine_tables([])\nwb_set_cell(1,1,1)",
        "read_table(wb_set_cell(1,1,1))",
        "print(wb_set_cell(1,1,5))",
        "x='different.xlsx'\ncombine_tables([],report=x)",
        "f=wb_set_cell\nf(1,1,2)",
        "import os\nx=list_files()\nos.remove('unexpected')",
        "combine_tables([], report='different.xlsx', **params)",
    ] {
        assert!(!approved(script));
    }
    assert!(approved("read_table('/input/a.csv')"));
    assert!(approved(
        "import os, json\nr=list_files_page('/input')\nprint(json.dumps(r)[:90])"
    ));
    assert!(approved(
        "for e in list_files('/input'):\n    print(e.get('path'))"
    ));
    assert!(approved("files = list_files('/input')\nprint(files)"));
    assert!(approved(
        "src = {'folder':'/input'}\nr = combine_tables(src, report='result.xlsx')\nr"
    ));
    assert_eq!(
        total_tokens(&[
            Request {
                tokens: Some(4),
                ..Default::default()
            },
            Request::default()
        ]),
        None
    );
    assert_eq!(total_tokens(&[]), None);
    assert_eq!(
        total_tokens(&[Request {
            tokens: Some(4),
            ..Default::default()
        }]),
        Some(4)
    );
}

#[test]
fn model_eval_reads_only_the_selected_profile_without_migrating_it() {
    let env = TestEnv::new("model-eval-config");
    let profile = env.path("ai.ini");
    assert!(AiConfig::evaluation_config(&profile).is_err());
    for partial in ["model=test-model", "base_url=https://example.invalid/v1"] {
        std::fs::write(&profile, format!("{partial}\napi_key=fixture\n")).unwrap();
        assert!(AiConfig::evaluation_config(&profile).is_err());
    }
    let original = "model=test-model\nbase_url=https://example.invalid/v1\napi_key=fixture\n";
    std::fs::write(&profile, original).unwrap();
    let cfg = AiConfig::evaluation_config(&profile).unwrap();
    assert_eq!(cfg.model, "test-model");
    assert_eq!(cfg.base_url, "https://example.invalid/v1");
    assert!(cfg.has_api_key());
    assert_eq!(std::fs::read_to_string(&profile).unwrap(), original);
}

fn write_valid_installments_report_fixture(env: &TestEnv) -> (std::path::PathBuf, Vec<Request>) {
    use sheetcore::model::{Cell, Sheet, Value, Workbook};
    let out = env.path("reports");
    std::fs::create_dir_all(&out).unwrap();
    let mut book = Workbook::new_blank();
    book.sheets = [
        "核销汇总",
        "未收齐",
        "金额差异",
        "未匹配",
        "异常清单",
        "核销明细",
        "来源清单",
    ]
    .into_iter()
    .map(Sheet::new)
    .collect();
    let num = |n: f64| Cell {
        value: Value::Number(n),
        formula: None,
    };
    let text = |s: &str| Cell {
        value: Value::Text(s.into()),
        formula: None,
    };
    book.sheet_mut(0).set(1, 4, num(1.0));
    book.sheet_mut(0).set(3, 5, num(70.0));
    book.sheet_mut(0).set(3, 7, num(5.0));
    book.sheet_mut(1).set(1, 1, text("002"));
    book.sheet_mut(1).set(1, 2, text("乙"));
    book.sheet_mut(1).set(1, 6, num(70.0));
    book.sheet_mut(3).set(1, 1, text("999"));
    let report_path = out.join("result.xlsx");
    sheetcore::xlsx::save_atomic(&report_path, &book).unwrap();

    let proof = json!({
        "complete": true,
        "mapped": true,
        "report_created": true,
        "report_verified": true,
        "coverage_verified": true,
        "failed": false,
        "multiple": false,
        "stale": false,
        "files": 3,
        "compared": true,
        "rows": 6,
        "issues": 2,
        "mode": "one_to_many",
        "amount_flow": "receivable",
        "tax_basis": "inclusive",
        "balances": [["CNY", 7000, 500]],
    });
    let requests = vec![Request {
        proof: Some(proof),
        tool_error: false,
        ..Request::default()
    }];
    (out, requests)
}

fn installments_summary_message(out: &Path, content: &str) -> AiMessage {
    AiMessage {
        role: AiRole::Assistant,
        content: content.to_owned(),
        reasoning: String::new(),
        reasoning_open: false,
        tool_logs: Vec::new(),
        timeline: Vec::new(),
        error: None,
        undo_ids: Vec::new(),
        exported_files: vec![crate::ai_agent::AiExportedFile {
            host_path: out.join("result.xlsx"),
            display_name: "result.xlsx".into(),
            virtual_path: "/output/result.xlsx".into(),
            bytes_written: 1,
        }],
    }
}

#[test]
fn m5p3d2_947_installments_summary_accepts_integer_and_decimal_forms() {
    let env = TestEnv::new("m5p3d2-947-accepts");
    let (out, requests) = write_valid_installments_report_fixture(&env);
    for summary in [
        "请查看本次核对结果（CNY 未收齐 70.00，未分配回款 5.00）。",
        "汇总说明：未收齐 70，未分配 5。",
        "客户乙未收齐 70.0 元，无法匹配流水 5.0 元。",
        "未收齐客户：乙（订单 002），应收 90，已收 20，差异 70 元；无法匹配流水：单号 999，金额 5 元。",
        "未收齐订单 1 笔，未收齐金额 CNY 70；未匹配流水 1 笔，未分配回款 CNY 5.00。",
    ] {
        let msg = installments_summary_message(&out, summary);
        assert_eq!(
            score(Some(&msg), false, &out, Question::Installments, &requests),
            Ok(()),
            "valid installments summary should pass: {summary}"
        );
    }
}

#[test]
fn m5p3d2_947_installments_summary_rejects_wrong_multidigit_values() {
    let env = TestEnv::new("m5p3d2-947-wrong-values");
    let (out, requests) = write_valid_installments_report_fixture(&env);
    for summary in [
        "未收齐 170.00，未分配 15.00",
        "请查看本次核对结果（CNY 未收齐 170.00，未分配回款 15.00）。",
        "未收齐 170，未分配 5",
        "未收齐 70，未分配 15",
        "未收齐 1,070.00，未分配 1,005.00",
        "未收齐 70.005，未分配 5.00",
        "未收齐 -70.00，未分配 5.00",
        "请查看本次核对结果：70.00 和 5.00。",
    ] {
        let msg = installments_summary_message(&out, summary);
        assert_eq!(
            score(Some(&msg), false, &out, Question::Installments, &requests),
            Err("missing_balance_summary"),
            "invalid summary must be rejected: {summary}"
        );
    }
}

#[test]
fn m5p3d2_947_installments_summary_rejects_swapped_field_values() {
    let env = TestEnv::new("m5p3d2-947-swapped");
    let (out, requests) = write_valid_installments_report_fixture(&env);
    for summary in [
        "请查看本次核对结果（CNY 未收齐 5.00，未分配回款 70.00）。",
        "未收齐 5，未分配 70",
        "未分配回款 70.00，未收齐 5.00",
        "无法匹配流水 70 元，未收齐客户乙 5 元。",
        "差异 5.00 元；未匹配回款 70.00 元。",
    ] {
        let msg = installments_summary_message(&out, summary);
        assert_eq!(
            score(Some(&msg), false, &out, Question::Installments, &requests),
            Err("missing_balance_summary"),
            "swapped field summary must be rejected: {summary}"
        );
    }
}

// Running this test can incur a charge. Neither normal tests nor the default
// script mode are authorized to contact a provider.
#[test]
#[ignore = "requires an explicitly selected model endpoint and may incur charges"]
fn model_eval_live_business_cases() {
    assert_eq!(
        std::env::var("CELLAN_EVAL_MODE").as_deref(),
        Ok("explicit_live")
    );
    // Only this explicitly selected ignored test can read the application profile.
    // Load it once, before TestEnv redirects the user directories for each case.
    let cfg = if std::env::var("CELLAN_EVAL_USE_APP").as_deref() == Ok("1") {
        let root = std::env::var_os("LOCALAPPDATA").expect("missing application profile");
        AiConfig::evaluation_config(&Path::new(&root).join("CELLAN").join("ai.ini"))
            .expect("configure a working AI provider in CELLAN before evaluation")
    } else {
        AiConfig {
            base_url: std::env::var("CELLAN_EVAL_BASE_URL").expect("explicit endpoint required"),
            model: std::env::var("CELLAN_EVAL_MODEL").expect("explicit model required"),
            // TestEnv removes SC_* before creating the app and its child workers.
            api_key: std::env::var("SC_CELLAN_EVAL_API_KEY").unwrap_or_default(),
            ..Default::default()
        }
    };
    assert!(
        cfg.endpoint().is_ok(),
        "invalid evaluation endpoint, model or key"
    );
    run_suite(Some(&cfg))
}
