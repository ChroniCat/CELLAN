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
struct Request {
    tokens: Option<u64>,
    proof: Option<JsonValue>,
    tool_error: bool,
    error_code: Option<String>,
}
type Meter = Arc<Mutex<Vec<Request>>>;

// Only requests launched with this case's temporary config are metered.
// Each HTTP stream has a dedicated thread. Ignore usage from unrelated
// protocol tests and late events from cancelled cases.
static ACTIVE: Mutex<Option<(String, Meter)>> = Mutex::new(None);
static SEQ: AtomicUsize = AtomicUsize::new(0);
thread_local! {
    static CURRENT: RefCell<Option<(Meter, usize)>> = const { RefCell::new(None) };
}

pub(super) fn meter_request(cfg: &AiConfig, mut body: JsonValue) -> JsonValue {
    CURRENT.set(None);
    let active = ACTIVE.lock().unwrap();
    let Some((_, meter)) = active.as_ref().filter(|(id, _)| *id == cfg.provider_id) else {
        return body;
    };
    let mut sample = Request::default();
    if let Some(messages) = body["messages"].as_array() {
        for msg in messages.iter().rev().take_while(|m| m["role"] == "tool") {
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
    let mut requests = meter.lock().unwrap();
    CURRENT.set(Some((meter.clone(), requests.len())));
    requests.push(sample);
    if std::env::var("CELLAN_EVAL_OMIT_USAGE").as_deref() != Ok("1")
        || cfg.model == "offline-replay"
    {
        body["stream_options"] = json!({"include_usage":true});
    }
    body
}

// A provider may send usage in a separate network read after finish_reason.
// Only metered test streams requesting usage should wait for this trailer.
pub(super) fn awaiting_usage() -> bool {
    CURRENT.with_borrow(|slot| {
        slot.as_ref().is_some_and(|(meter, index)| {
            std::env::var("CELLAN_EVAL_OMIT_USAGE").as_deref() != Ok("1")
                && meter.lock().unwrap()[*index].tokens.is_none()
        })
    })
}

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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Question {
    Consolidate,
    Installments,
    Grouped,
    Remap,
}

const CASES: [Question; 4] = [
    Question::Consolidate,
    Question::Installments,
    Question::Grouped,
    Question::Remap,
];

impl Question {
    fn id(self) -> &'static str {
        match self {
            Self::Consolidate => "consolidate",
            Self::Installments => "installments",
            Self::Grouped => "grouped",
            Self::Remap => "remap",
        }
    }

    fn prompt(self) -> &'static str {
        match self {
            Self::Consolidate => {
                "合并文件夹内所有文件，按第一张表的列名和顺序对应，保留文本订单号及来源行号，导出 result.xlsx。"
            }
            Self::Installments => {
                "按订单号核对所有附件，orders 是含税应收，paid 是含税回款，考虑分次付款。列出未收齐的客户、差异和无法匹配的流水，导出 result.xlsx，给我一份汇总说明。"
            }
            Self::Grouped => {
                "按单据编号核对所有附件中的订单 orders 和回款 paid，考虑合并付款，双方均有多笔的组留待复核。导出 result.xlsx。"
            }
            Self::Remap => {
                "将所有附件合并成 result.xlsx，统一为订单号、金额两列。a 的订单号与金额分别在 A、B 列，b 的单号与实付额分别在 C、A 列。不要合并备注，保留来源行号。"
            }
        }
    }

    fn files(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Consolidate => &[
                ("a.csv", "订单号,金额\n001,100\n"),
                ("nested/b.csv", "金额,订单编号\n30,002\n"),
            ],
            Self::Installments => &[
                (
                    "orders/a.csv",
                    "订单号,客户名称,含税应收金额,币种\n001,甲,100,CNY\n002,乙,90,CNY\n",
                ),
                (
                    "paid/a.csv",
                    "含税实收金额,订单编号,币种\n30,001,CNY\n20,002,CNY\n",
                ),
                (
                    "paid/b.csv",
                    "订单号,币种,含税实收金额\n001,CNY,70\n999,CNY,5\n",
                ),
            ],
            Self::Grouped => &[
                ("orders/a.csv", "单据编号,金额\nA,30\nB,60\nA,70\nB,40\n"),
                ("paid/a.csv", "单据编号,金额\nA,100\nB,20\nB,80\n"),
            ],
            Self::Remap => &[
                ("a.csv", "订单号,金额\n001,100\n"),
                ("b.csv", "实付额,备注,单号\n30,应排除,002\n"),
            ],
        }
    }

    // Deterministic responses belong only to the loopback test server.
    // These scripts and expected answers are never sent to the live model.
    fn replay(self, index: usize) -> Option<&'static str> {
        match (self, index) {
            (Self::Consolidate, 0) | (Self::Remap, 0) => {
                Some("combine_tables({'folder':'/input'}, report='result.xlsx', verify_all=True)")
            }
            (Self::Installments, 0) => Some(
                "reconcile_ledgers({'folder':'/input/orders'}, {'folder':'/input/paid'}, mode='one_to_many', report='result.xlsx', verify_all=True)",
            ),
            (Self::Grouped, 0) => Some(
                "reconcile_ledgers({'folder':'/input/orders'}, {'folder':'/input/paid'}, mode='many_to_one', report='result.xlsx', verify_all=True)",
            ),
            (Self::Remap, 1) => Some(
                "combine_tables([{'path':'/input/a.csv','columns':{'订单号':'A','金额':'B'}},{'path':'/input/b.csv','header_row':1,'columns':{'订单号':'C','金额':'A'}}], report='result.xlsx', verify_all=True)",
            ),
            _ => None,
        }
    }

    fn verify(self, book: &sheetcore::Workbook, proof: &JsonValue) -> bool {
        if ![
            "complete",
            "mapped",
            "report_created",
            "report_verified",
            "coverage_verified",
        ]
        .iter()
        .all(|&k| proof[k] == true)
            || !["failed", "multiple", "stale"]
                .iter()
                .all(|&k| proof[k] == false)
            || proof["files"] != self.files().len()
            || book.load_incomplete
        {
            return false;
        }
        let names: Vec<_> = book
            .sheets
            .iter()
            .map(|sheet| sheet.name.as_str())
            .collect();
        let text = |si, r, c, s: &str| book.sheet(si).value(r, c) == Value::Text(s.into());
        let num = |si, r, c, n| book.sheet(si).value(r, c) == Value::Number(n);
        match self {
            Self::Consolidate | Self::Remap => {
                names == ["汇总明细", "来源清单", "字段映射"]
                    && proof["rows"] == 2
                    && text(0, 0, 2, "订单号")
                    && text(0, 0, 3, "金额")
                    && num(0, 1, 1, 2.)
                    && num(0, 2, 1, 2.)
                    && text(0, 1, 2, "001")
                    && text(0, 1, 3, "100")
                    && text(0, 2, 2, "002")
                    && text(0, 2, 3, "30")
                    && book.sheet(0).used_bounds() == Some((0, 0, 2, 3))
            }
            Self::Installments | Self::Grouped => {
                if names
                    != [
                        "核销汇总",
                        "未收齐",
                        "金额差异",
                        "未匹配",
                        "异常清单",
                        "核销明细",
                        "来源清单",
                    ]
                    || proof["compared"] != true
                    || !num(0, 1, 4, 1.)
                {
                    return false;
                }
                if self == Self::Installments {
                    proof["rows"] == 6
                        && proof["issues"] == 2
                        && proof["mode"] == "one_to_many"
                        && proof["amount_flow"] == "receivable"
                        && proof["tax_basis"] == "inclusive"
                        && proof["balances"] == json!([["CNY", 7000, 500]])
                        && num(0, 3, 5, 70.)
                        && num(0, 3, 7, 5.)
                        && text(1, 1, 1, "002")
                        && text(1, 1, 2, "乙")
                        && num(1, 1, 6, 70.)
                        && text(3, 1, 1, "999")
                } else {
                    proof["rows"] == 7
                        && proof["issues"] == 1
                        && proof["mode"] == "many_to_one"
                        && num(0, 1, 6, 1.)
                        && num(0, 3, 4, 100.)
                        && num(0, 3, 8, 100.)
                        && num(0, 3, 9, 100.)
                        && text(4, 1, 1, "B")
                }
            }
        }
    }
}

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

fn replay(mut stream: TcpStream, q: Question, index: usize) -> std::io::Result<()> {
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
    if data["stream_options"]["include_usage"] != true
        || !data["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|m| m["role"] == "user" && m["content"] == q.prompt())
        })
    {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let event = match q.replay(index) {
        Some(code) => {
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":format!("call_{index}"),"type":"function",
            "function":{"name":"run_python","arguments":json!({"summary":"核对来源与交付","code":code}).to_string()}}]},"finish_reason":"tool_calls"}]})
        }
        None => {
            json!({"choices":[{"delta":{"content":"请查看本次核对结果。"},"finish_reason":"stop"}]})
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
    let meter = Meter::default();
    *ACTIVE.lock().unwrap() = Some((id, meter.clone()));
    let timeout = Duration::from_secs(if live.is_some() { 180 } else { 30 });
    let started = Instant::now();
    app.start_ai_prompt(q.prompt().into());
    if let Some(turn) = app.ai.active_round.as_mut() {
        turn.restrict_to_business_evaluation();
    }
    let mut index = 0;
    let mut approvals = 0;
    let mut failure = None;
    while app.ai.busy || app.ai.confirmation_label.is_some() {
        app.poll_ai(&ctx);
        if started.elapsed() > timeout || meter.lock().unwrap().len() > 10 || approvals > 12 {
            failure = Some("budget_or_timeout");
            break;
        }
        if app.ai.confirmation_label.is_some() {
            if !app
                .ai
                .pending_python
                .as_ref()
                .is_some_and(|p| approved(&p.code))
            {
                failure = Some("outside_eval_scope");
                break;
            }
            approvals += 1;
            app.answer_ai_confirmation(true, &ctx);
        }
        if let Some(listener) = &listener {
            match listener.accept() {
                Ok((stream, _)) => {
                    if replay(stream, q, index).is_err() {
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
    ACTIVE.lock().unwrap().take();
    let requests = meter.lock().unwrap();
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
        "approved_scripts":approvals,"rounds_with_tool_errors":requests.iter().filter(|r|r.tool_error).count(),
        "tool_error_codes":requests.iter().filter_map(|r|r.error_code.as_ref()).collect::<Vec<_>>(),
        "exported_files":app.ai.messages.last().map_or(0,|m|m.exported_files.len())})
}

fn run_suite(live: Option<&AiConfig>) {
    let samples = CASES.map(|q| evaluate(q, live));
    let passed = samples.iter().filter(|v| v["passed"] == true).count();
    let sum = |k: &str| {
        samples
            .iter()
            .try_fold(0u64, |sum, v| sum.checked_add(v[k].as_u64()?))
    };
    let report = json!({"schema_version":1,
        "mode":if live.is_some(){"live"}else{"loopback_replay"},
        "token_source":if live.is_some(){"provider_usage_or_null"}else{"synthetic_usage"},
        "cases":samples.len(),"passed":passed,"failed":samples.len()-passed,
        "success_rate":passed as f64/samples.len() as f64,
        "error_rate":(samples.len()-passed) as f64/samples.len() as f64,
        "tokens":sum("tokens"),"model_calls":sum("model_calls"),"elapsed_ms":sum("elapsed_ms"),
        "samples":samples});
    println!("CELLAN_MODEL_EVAL={report}");
    assert_eq!(passed, samples.len(), "one or more evaluation cases failed");
    if live.is_none() {
        assert_eq!(report["model_calls"], 9);
        assert_eq!(report["tokens"], 270);
        assert_eq!(samples[3]["rounds_with_tool_errors"], 1);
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
