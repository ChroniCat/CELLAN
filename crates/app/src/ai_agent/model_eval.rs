//! Natural-language evaluation with synthetic files, the real agent loop,
//! confirmation flow, Monty worker and freshly reopened Excel exports.
//! Running the normal suite never calls a user-supplied model service.
use super::*;
use crate::test_env::TestEnv;
use ruff_python_ast::{Expr, Stmt};
use std::cell::RefCell;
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
    tool_results: usize,
    repair: Option<&'static str>,
    proof: Option<JsonValue>,
    tool_error: bool,
    error_code: Option<String>,
}
type Meter = Arc<Mutex<Vec<Request>>>;

// Only requests launched with this case's temporary config are metered.
// Each HTTP stream has a dedicated thread. Ignore usage from unrelated
// protocol tests and late events from cancelled cases.
#[allow(dead_code)]
static ACTIVE: Mutex<Option<(String, Meter)>> = Mutex::new(None);
static SEQ: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    #[allow(dead_code)]
    static CURRENT: RefCell<Option<(Meter, usize)>> = const { RefCell::new(None) };
}

// Observe canonical tool messages before a text-only provider folds them into
// an assistant execution record. HTTP byte counts still use the final body.
pub(super) fn observations(messages: &[JsonValue]) -> Request {
    let mut sample = Request::default();
    if let Some(text) = messages
        .last()
        .filter(|m| m["role"] == "user")
        .and_then(|m| m["content"].as_str())
        .filter(|t| t.starts_with("[程序提示] 上一轮工具调用解析失败"))
    {
        sample.repair = Some(if text.contains("单独提交") {
            "batch"
        } else if text.contains("本轮任务不符") {
            "unexpected_operation"
        } else if text.contains("folder") || text.contains("表头") || text.contains("来源") {
            "sources"
        } else if text.contains("report") {
            "report"
        } else {
            "invalid_call"
        });
    }
    let is_env_ctx = |m: &JsonValue| {
        m["role"] == "user"
            && m["content"]
                .as_str()
                .is_some_and(|t| t.trim_start().starts_with("<environment_context>"))
    };
    {
        for msg in messages
            .iter()
            .rev()
            .skip_while(|m| is_env_ctx(m))
            .take_while(|m| m["role"] == "tool")
        {
            sample.tool_results += 1;
            let Some(data) = msg["content"]
                .as_str()
                .and_then(|s| serde_json::from_str::<JsonValue>(s).ok())
            else {
                continue;
            };
            if data["ok"] == false {
                sample.tool_error = true;
                sample.error_code = data["error_code"]
                    .as_str()
                    .filter(|s| {
                        s.len() <= 64 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
                    })
                    .map(str::to_owned);
            }
            if sample.proof.is_none() {
                sample.proof = data
                    .get("ledger_check")
                    .or_else(|| data.get("combine_check"))
                    .cloned();
            }
        }
    }
    sample
}

#[allow(dead_code)]
pub(super) fn meter_request(cfg: &AiConfig, mut body: JsonValue, mut sample: Request) -> JsonValue {
    CURRENT.set(None);
    let active = ACTIVE.lock().unwrap();
    let Some((_, meter)) = active.as_ref().filter(|(id, _)| *id == cfg.provider_id) else {
        return body;
    };
    if std::env::var("CELLAN_EVAL_OMIT_USAGE").as_deref() != Ok("1")
        || cfg.model == "offline-replay"
    {
        body["stream_options"] = json!({"include_usage":true});
    }
    sample.request_bytes = serde_json::to_vec(&body).expect("serialize request").len();
    let mut requests = meter.lock().unwrap();
    CURRENT.set(Some((meter.clone(), requests.len())));
    requests.push(sample);
    body
}

// A provider may send usage in a separate network read after finish_reason.
// Only metered test streams requesting usage should wait for this trailer.
#[allow(dead_code)]
pub(super) fn awaiting_usage() -> bool {
    CURRENT.with_borrow(|slot| {
        slot.as_ref().is_some_and(|(meter, index)| {
            std::env::var("CELLAN_EVAL_OMIT_USAGE").as_deref() != Ok("1")
                && meter.lock().unwrap()[*index].tokens.is_none()
        })
    })
}

#[allow(dead_code)]
pub(super) fn meter_response(frame: &JsonValue) {
    let Some(usage) = frame.get("usage") else {
        return;
    };
    if let Some(total) = usage["total_tokens"].as_u64().or_else(|| {
        usage["prompt_tokens"]
            .as_u64()?
            .checked_add(usage["completion_tokens"].as_u64()?)
    }) {
        CURRENT.with_borrow(|slot| {
            if let Some((meter, index)) = slot {
                meter.lock().unwrap()[*index].tokens = Some(total);
            }
        });
    }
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
    if q == Question::Installments
        && !(last.content.contains("70.00") && last.content.contains("5.00"))
    {
        return Err("missing_balance_summary");
    }
    Ok(())
}

#[cfg(test)]
fn collect_live_rollout_requests(app: &SheetApp) -> Vec<Request> {
    use crate::ai_runtime::{
        protocol::{AgentItem, RolloutPayload},
        rollout::RolloutRecorder,
    };
    let mut requests = Vec::new();
    let Some(path) = app.list_ai_rollouts().into_iter().next() else {
        return requests;
    };
    let Ok(records) = RolloutRecorder::load_session(&path) else {
        return requests;
    };
    let mut current_tool_count = 0usize;
    let mut current_err = false;
    let mut current_code = None;
    let mut current_proof = None;
    for rec in records {
        if let RolloutPayload::Item(item) = rec.payload {
            match item {
                AgentItem::ToolOutput { output, ok, .. } => {
                    current_tool_count += 1;
                    if !ok || output["ok"] == false {
                        current_err = true;
                        current_code = output["error_code"]
                            .as_str()
                            .map(str::to_owned);
                    }
                    if current_proof.is_none() {
                        current_proof = output
                            .get("ledger_check")
                            .or_else(|| output.get("combine_check"))
                            .cloned();
                    }
                }
                AgentItem::AssistantMessage { .. } => {
                    requests.push(Request {
                        tokens: None,
                        request_bytes: 0,
                        tool_results: current_tool_count,
                        repair: None,
                        proof: current_proof.take(),
                        tool_error: current_err,
                        error_code: current_code.take(),
                    });
                    current_tool_count = 0;
                    current_err = false;
                }
                _ => {}
            }
        }
    }
    if current_tool_count > 0 || current_proof.is_some() {
        requests.push(Request {
            tokens: None,
            request_bytes: 0,
            tool_results: current_tool_count,
            repair: None,
            proof: current_proof,
            tool_error: current_err,
            error_code: current_code,
        });
    }
    if app.ai.token_usage.total_tokens > 0 && !requests.is_empty() {
        requests[0].tokens = Some(app.ai.token_usage.total_tokens);
        for req in requests.iter_mut().skip(1) {
            req.tokens = Some(0);
        }
    }
    requests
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
    if live.is_some() {
        app.ai.cfg.enable_rollout = true;
    }
    let meter = Meter::default();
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
                    if replay(stream, q, index, &meter).is_err() {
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
    let requests = if live.is_some() && meter.lock().unwrap().is_empty() {
        collect_live_rollout_requests(&app)
    } else {
        std::mem::take(&mut *meter.lock().unwrap())
    };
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
