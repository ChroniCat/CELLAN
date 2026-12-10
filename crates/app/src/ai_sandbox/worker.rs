//! Headless sandbox worker runtime (`CELLAN.exe --sandbox-worker`).
//!
//! Runs Monty 1.7.0 (`MontyRepl`) inside an isolated zero-filesystem subprocess:
//! - receives NO host mount paths and NEVER touches `std::fs`
//! - delegates ALL `OsCall` operations to the parent host over framed stdio IPC
//! - delegates ALL `HostCall` operations to the parent host over framed stdio IPC
//! - preserves Python globals, functions, and imports across `ParentMsg::Exec` calls
//!   inside a persistent warm session (`ParentMsg::StartSession` ... `ParentMsg::Shutdown`)
//! - supports legacy single-shot `ParentMsg::Start` over the exact same `MontyRepl` loop
//! - installs a panic hook emitting `WorkerMsg::Fatal` before unwinding

use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead, Write};
use std::mem;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use monty::{Dump, MontyRepl, ReplProgress, ReplStartError, Session, SessionRef, dump};
use monty_types::unstable::{self, MontyNode};
use monty_types::{
    CallArgs, CompileOptions, ExcType, ExtFunctionResult, MontyException, MontyObject,
    NameLookupResult, ObjectRef, OsFunctionCall, OsPolicy, PrintWriter, ResourceTracker, SleepMode,
};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use super::protocol::{
    DEFAULT_HOST_FUNCTIONS, ExecRequest, HostRequest, HostResponse, ParentMsg, SandboxStats,
    WorkerMsg, read_frame, write_frame,
};

const MAX_CONVERT_DEPTH: usize = 64;
const MAX_CONVERT_NODES: usize = 250_000;
const DEFAULT_STDOUT_CAP_BYTES: usize = 64 * 1024;
const MAX_FATAL_MESSAGE_BYTES: usize = 4 * 1024;
const SCRIPT_NAME: &str = "cellan_script.py";

static FATAL_FRAME_SENT: AtomicBool = AtomicBool::new(false);

fn install_worker_panic_hook() {
    FATAL_FRAME_SENT.store(false, Ordering::SeqCst);
    panic::set_hook(Box::new(|info| {
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "worker panicked".to_owned()
        };
        let raw_message = if let Some(loc) = info.location() {
            format!(
                "panic at {}:{}:{}: {payload}",
                loc.file(),
                loc.line(),
                loc.column()
            )
        } else {
            format!("panic: {payload}")
        };
        let message = truncate_utf8(&raw_message, MAX_FATAL_MESSAGE_BYTES);
        let _ = writeln!(io::stderr(), "[sandbox-worker] {message}");
        if !FATAL_FRAME_SENT.swap(true, Ordering::SeqCst) {
            let mut stdout = io::stdout();
            let _ = write_frame(&mut stdout, &WorkerMsg::Fatal { message });
        }
    }));
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = s[..end].to_owned();
    out.push_str("...[truncated]");
    out
}

/// Entry point invoked by `main.rs` when launched with `--sandbox-worker`.
///
/// Never touches GUI, `%LOCALAPPDATA%`, single-instance locks, or host filesystem.
#[must_use]
pub fn run_worker_stdio() -> i32 {
    suppress_crash_dialogs();
    install_worker_panic_hook();
    let stdin = io::stdin();
    let stdout = io::stdout();
    match panic::catch_unwind(panic::AssertUnwindSafe(|| {
        run_worker_over_streams(stdin.lock(), stdout)
    })) {
        Ok(Ok(())) => 0,
        Ok(Err(err)) => {
            let _ = writeln!(io::stderr(), "[sandbox-worker] fatal: {err}");
            1
        }
        Err(_) => 101,
    }
}

/// Runs a sandbox worker loop over arbitrary buffered streams.
///
/// Used both by `run_worker_stdio()` (real subprocess stdin/stdout) and by
/// `run_sandbox_in_process()` (in-memory pipe streams).
pub fn run_worker_over_streams<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
) -> Result<(), String> {
    let first_msg = read_frame::<_, ParentMsg>(&mut reader, false)
        .map_err(|e| format!("failed to read initial ParentMsg: {e}"))?;

    let pid = std::process::id();
    let os_policy = OsPolicy {
        sleep: SleepMode::CallHost,
        ..OsPolicy::default()
    };
    let mut repl = MontyRepl::new(
        SCRIPT_NAME,
        ResourceTracker::default(),
        CompileOptions::default(),
    )
    .with_os_policy(os_policy);
    let mut next_call_id = 1u64;

    match first_msg {
        Some(ParentMsg::StartSession) => {
            write_frame(&mut writer, &WorkerMsg::Ready { pid })
                .map_err(|e| format!("failed to write Ready frame: {e}"))?;

            // The next request carries the parent's commit decision. Keep one
            // pre-feed snapshot, so a rejected patch and a Python exception
            // both undo in-place mutations, without replaying any host calls.
            let mut checkpoint = None;
            loop {
                let next_msg = read_frame::<_, ParentMsg>(&mut reader, false)
                    .map_err(|e| format!("failed to read session ParentMsg: {e}"))?;
                let req = match next_msg {
                    Some(ParentMsg::Exec(req)) => {
                        drop(checkpoint.take());
                        checkpoint = Some(
                            dump(SCRIPT_NAME, None, &[], SessionRef::Idle(&repl))
                                .map_err(|e| format!("failed to checkpoint Python session: {e}"))?,
                        );
                        req
                    }
                    Some(ParentMsg::RollbackAndExec(req)) => {
                        let bytes = checkpoint.as_deref().ok_or("missing Python checkpoint")?;
                        // Free the rejected heap before decoding. Repeated failures
                        // can reuse the same, locally produced immutable snapshot.
                        drop(repl);
                        let saved = Dump::load(bytes)
                            .map_err(|e| format!("failed to restore Python session: {e}"))?;
                        let Session::Idle(previous) = saved.state else {
                            return Err("expected an idle Python checkpoint".into());
                        };
                        repl = *previous;
                        req
                    }
                    Some(ParentMsg::Shutdown) | None => {
                        return Ok(());
                    }
                    Some(other) => {
                        let msg = format!(
                            "unexpected {} while worker session was idle",
                            parent_msg_kind(&other)
                        );
                        let _ = write_frame(
                            &mut writer,
                            &WorkerMsg::Fatal {
                                message: msg.clone(),
                            },
                        );
                        return Err(msg);
                    }
                };
                repl = execute_repl_request(
                    repl,
                    req,
                    pid,
                    &mut next_call_id,
                    &mut reader,
                    &mut writer,
                )?;
            }
        }
        Some(ParentMsg::Start(start_req)) => {
            write_frame(&mut writer, &WorkerMsg::Ready { pid })
                .map_err(|e| format!("failed to write Ready frame: {e}"))?;
            let exec_req = ExecRequest {
                code: start_req.code,
                limits: start_req.limits,
                host_functions: start_req.host_functions,
            };
            let _repl = execute_repl_request(
                repl,
                exec_req,
                pid,
                &mut next_call_id,
                &mut reader,
                &mut writer,
            )?;
            Ok(())
        }
        Some(ParentMsg::Shutdown) | None => Ok(()),
        Some(other) => {
            let msg = format!(
                "expected ParentMsg::StartSession or ParentMsg::Start as first message, got {}",
                parent_msg_kind(&other)
            );
            let _ = write_frame(
                &mut writer,
                &WorkerMsg::Fatal {
                    message: msg.clone(),
                },
            );
            Err(msg)
        }
    }
}

fn parent_msg_kind(msg: &ParentMsg) -> &'static str {
    match msg {
        ParentMsg::StartSession => "StartSession",
        ParentMsg::Exec(_) => "Exec",
        ParentMsg::RollbackAndExec(_) => "RollbackAndExec",
        ParentMsg::Shutdown => "Shutdown",
        ParentMsg::Start(_) => "Start",
        ParentMsg::HostReply { .. } => "HostReply",
        ParentMsg::OsReply { .. } => "OsReply",
    }
}

fn finish_abort(res: Result<ReplProgress, Box<ReplStartError>>) -> (MontyRepl, String) {
    match res {
        Err(err) => {
            let ReplStartError { repl, error } = *err;
            (repl, error.to_string())
        }
        Ok(progress) => (
            progress.into_repl(),
            "RuntimeError: execution aborted".to_owned(),
        ),
    }
}

fn execute_repl_request<R: BufRead, W: Write>(
    mut repl: MontyRepl,
    req: ExecRequest,
    pid: u32,
    next_call_id: &mut u64,
    reader: &mut R,
    writer: &mut W,
) -> Result<MontyRepl, String> {
    let started = Instant::now();
    let mut stats = SandboxStats {
        worker_pid: Some(pid),
        ..SandboxStats::default()
    };

    let allowed_functions: HashSet<String> = if req.host_functions.is_empty() {
        DEFAULT_HOST_FUNCTIONS
            .iter()
            .map(|&name| name.to_owned())
            .collect()
    } else {
        req.host_functions.into_iter().collect()
    };

    let monty_limits = req.limits.to_monty_resource_limits();
    let max_suspensions = monty_limits.max_suspensions;
    let stdout_cap = if req.limits.max_stdout_bytes == 0 {
        DEFAULT_STDOUT_CAP_BYTES
    } else {
        req.limits.max_stdout_bytes
    };

    *repl.tracker_mut() = ResourceTracker::new(monty_limits);

    let mut stdout = String::new();
    let mut progress = match repl.feed_start(
        &req.code,
        Vec::new(),
        PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
    ) {
        Ok(p) => p,
        Err(err) => {
            let ReplStartError { repl, error } = *err;
            stats.elapsed_ms = started.elapsed().as_millis() as u64;
            send_finished(
                writer,
                false,
                JsonValue::Null,
                stdout,
                Some(error.to_string()),
                stats,
            )?;
            return Ok(repl);
        }
    };

    loop {
        match progress {
            ReplProgress::Complete { repl, value } => {
                stats.elapsed_ms = started.elapsed().as_millis() as u64;
                let mut budget = MAX_CONVERT_NODES;
                let value_json = object_ref_to_json(value.as_ref(), false, 0, &mut budget)
                    .unwrap_or_else(|_| JsonValue::String(value.py_repr()));
                send_finished(writer, true, value_json, stdout, None, stats)?;
                return Ok(repl);
            }
            ReplProgress::NameLookup(lookup) => {
                stats.suspensions += 1;
                if stats.suspensions > max_suspensions {
                    let exc = suspension_limit_exc(max_suspensions);
                    let (repl, err_msg) = finish_abort(
                        lookup.abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap))),
                    );
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    send_finished(writer, false, JsonValue::Null, stdout, Some(err_msg), stats)?;
                    return Ok(repl);
                }

                let answer = if lookup.object_id().is_none()
                    && allowed_functions.contains(lookup.name.as_str())
                {
                    NameLookupResult::Value(MontyObject::function(lookup.name.clone(), None))
                } else {
                    NameLookupResult::Undefined
                };

                progress = match lookup.resume(
                    answer,
                    PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                ) {
                    Ok(next) => next,
                    Err(err) => {
                        let ReplStartError { repl, error } = *err;
                        stats.elapsed_ms = started.elapsed().as_millis() as u64;
                        send_finished(
                            writer,
                            false,
                            JsonValue::Null,
                            stdout,
                            Some(error.to_string()),
                            stats,
                        )?;
                        return Ok(repl);
                    }
                };
            }
            ReplProgress::FunctionCall(call) => {
                stats.suspensions += 1;
                stats.host_calls += 1;
                if stats.suspensions > max_suspensions {
                    let exc = suspension_limit_exc(max_suspensions);
                    let (repl, err_msg) = finish_abort(
                        call.abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap))),
                    );
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    send_finished(writer, false, JsonValue::Null, stdout, Some(err_msg), stats)?;
                    return Ok(repl);
                }

                let ext_res = if call.object_id.is_some() {
                    ExtFunctionResult::Error(MontyException::new(
                        ExcType::TypeError,
                        Some("host object methods are not supported in CELLAN sandbox".into()),
                    ))
                } else if !allowed_functions.contains(call.function_name.as_str()) {
                    ExtFunctionResult::Error(MontyException::new(
                        ExcType::NameError,
                        Some(format!("name '{}' is not defined", call.function_name)),
                    ))
                } else {
                    match call_args_to_host_request(&call.function_name, &call.args) {
                        Err(msg) => ExtFunctionResult::Error(MontyException::new(
                            ExcType::TypeError,
                            Some(msg),
                        )),
                        Ok(op) => {
                            let call_id = *next_call_id;
                            *next_call_id += 1;
                            match write_frame(writer, &WorkerMsg::HostCall { id: call_id, op }) {
                                Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                                    ExtFunctionResult::Error(MontyException::new(
                                        ExcType::ValueError,
                                        Some(format!("host call arguments exceed IPC limit: {e}")),
                                    ))
                                }
                                Err(e) => {
                                    return Err(format!("failed to send HostCall #{call_id}: {e}"));
                                }
                                Ok(()) => {
                                    let reply = match read_frame::<_, ParentMsg>(reader, false)
                                        .map_err(|e| {
                                            format!("failed to read HostReply #{call_id}: {e}")
                                        })? {
                                        Some(ParentMsg::HostReply { id, result })
                                            if id == call_id =>
                                        {
                                            result
                                        }
                                        Some(ParentMsg::HostReply { id, .. }) => {
                                            return Err(format!(
                                                "mismatched HostReply id: expected {call_id}, got {id}"
                                            ));
                                        }
                                        Some(other) => {
                                            return Err(format!(
                                                "unexpected {} while waiting for HostReply #{call_id}",
                                                parent_msg_kind(&other)
                                            ));
                                        }
                                        None => {
                                            return Err(
                                                "parent closed IPC pipe before HostReply".into(),
                                            );
                                        }
                                    };
                                    host_response_to_ext_result(reply)
                                }
                            }
                        }
                    }
                };

                progress = match call.resume(
                    ext_res,
                    PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                ) {
                    Ok(next) => next,
                    Err(err) => {
                        let ReplStartError { repl, error } = *err;
                        stats.elapsed_ms = started.elapsed().as_millis() as u64;
                        send_finished(
                            writer,
                            false,
                            JsonValue::Null,
                            stdout,
                            Some(error.to_string()),
                            stats,
                        )?;
                        return Ok(repl);
                    }
                };
            }
            ReplProgress::OsCall(mut call) => {
                stats.suspensions += 1;
                stats.os_calls += 1;
                if stats.suspensions > max_suspensions {
                    let exc = suspension_limit_exc(max_suspensions);
                    let (repl, err_msg) = finish_abort(
                        call.abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap))),
                    );
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    send_finished(writer, false, JsonValue::Null, stdout, Some(err_msg), stats)?;
                    return Ok(repl);
                }

                // Move `OsFunctionCall` out without cloning; `ReplOsCall::resume` only reads its snapshot.
                let os_call = mem::replace(&mut call.function_call, OsFunctionCall::GetEnviron);
                let call_id = *next_call_id;
                *next_call_id += 1;

                let ext_res = match write_frame(
                    writer,
                    &WorkerMsg::OsCall {
                        id: call_id,
                        call: os_call,
                    },
                ) {
                    Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
                        ExtFunctionResult::Error(MontyException::new(
                            ExcType::ValueError,
                            Some(format!("OS call cannot be serialized over sandbox IPC: {e}")),
                        ))
                    }
                    Err(e) => {
                        return Err(format!("failed to send OsCall #{call_id}: {e}"));
                    }
                    Ok(()) => {
                        let reply = match read_frame::<_, ParentMsg>(reader, false)
                            .map_err(|e| format!("failed to read OsReply #{call_id}: {e}"))?
                        {
                            Some(ParentMsg::OsReply { id, result }) if id == call_id => result,
                            Some(ParentMsg::OsReply { id, .. }) => {
                                return Err(format!(
                                    "mismatched OsReply id: expected {call_id}, got {id}"
                                ));
                            }
                            Some(other) => {
                                return Err(format!(
                                    "unexpected {} while waiting for OsReply #{call_id}",
                                    parent_msg_kind(&other)
                                ));
                            }
                            None => {
                                return Err("parent closed IPC pipe before OsReply".into());
                            }
                        };
                        reply.into_ext_result()
                    }
                };

                progress = match call.resume(
                    ext_res,
                    PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                ) {
                    Ok(next) => next,
                    Err(err) => {
                        let ReplStartError { repl, error } = *err;
                        stats.elapsed_ms = started.elapsed().as_millis() as u64;
                        send_finished(
                            writer,
                            false,
                            JsonValue::Null,
                            stdout,
                            Some(error.to_string()),
                            stats,
                        )?;
                        return Ok(repl);
                    }
                };
            }
            ReplProgress::ResolveFutures(fut) => {
                let exc = MontyException::new(
                    ExcType::RuntimeError,
                    Some("async futures are not enabled in CELLAN sandbox".into()),
                );
                let (repl, err_msg) = finish_abort(
                    fut.abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap))),
                );
                stats.elapsed_ms = started.elapsed().as_millis() as u64;
                send_finished(writer, false, JsonValue::Null, stdout, Some(err_msg), stats)?;
                return Ok(repl);
            }
        }
    }
}

fn suspension_limit_exc(max_suspensions: usize) -> MontyException {
    MontyException::new(
        ExcType::RuntimeError,
        Some(format!("suspension limit exceeded ({max_suspensions})")),
    )
}

fn send_finished<W: Write>(
    writer: &mut W,
    ok: bool,
    value_json: JsonValue,
    stdout: String,
    error: Option<String>,
    stats: SandboxStats,
) -> Result<(), String> {
    let msg = WorkerMsg::Finished {
        ok,
        value_json,
        stdout: stdout.clone(),
        error,
        stats: stats.clone(),
    };
    match write_frame(writer, &msg) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => {
            let fallback = WorkerMsg::Finished {
                ok: false,
                value_json: JsonValue::Null,
                stdout: truncate_utf8(&stdout, DEFAULT_STDOUT_CAP_BYTES),
                error: Some(format!(
                    "ValueError: script return value exceeded sandbox IPC frame limit ({e})"
                )),
                stats,
            };
            write_frame(writer, &fallback)
                .map_err(|err| format!("failed to write fallback Finished frame: {err}"))
        }
        Err(e) => Err(format!("failed to write Finished frame: {e}")),
    }
}

fn call_args_to_host_request(name: &str, args: &CallArgs) -> Result<HostRequest, String> {
    let mut budget = MAX_CONVERT_NODES;
    let mut pos_args = Vec::with_capacity(args.args().len());
    for arg in args.args() {
        pos_args.push(object_ref_to_json(arg, true, 0, &mut budget)?);
    }
    let mut kw_map = BTreeMap::new();
    for (k, v) in args.kwargs() {
        let key = k
            .as_str()
            .ok_or_else(|| format!("keyword argument name must be str, got {}", k.type_name()))?;
        let val = object_ref_to_json(v, true, 0, &mut budget)?;
        kw_map.insert(key.to_owned(), val);
    }
    Ok(HostRequest {
        name: name.to_owned(),
        args: pos_args,
        kwargs: kw_map,
    })
}

fn host_response_to_ext_result(resp: HostResponse) -> ExtFunctionResult {
    match resp {
        HostResponse::Ok { value } => ExtFunctionResult::Return(json_to_monty(&value, 0)),
        HostResponse::Err { exc_type, message } => {
            ExtFunctionResult::Error(MontyException::new(exc_type.into_exc_type(), Some(message)))
        }
    }
}

fn object_ref_to_json(
    val: ObjectRef<'_>,
    strict_args: bool,
    depth: usize,
    budget: &mut usize,
) -> Result<JsonValue, String> {
    if depth > MAX_CONVERT_DEPTH {
        return Err(format!(
            "value nesting depth exceeded limit ({MAX_CONVERT_DEPTH})"
        ));
    }
    if *budget == 0 {
        return Err("value size exceeded IPC node budget".into());
    }
    *budget -= 1;

    match unstable::node(val) {
        MontyNode::None => Ok(JsonValue::Null),
        MontyNode::Bool(b) => Ok(JsonValue::Bool(*b)),
        MontyNode::Int(i) => Ok(JsonValue::Number(JsonNumber::from(*i))),
        MontyNode::BigInt(bi) => {
            let text = bi.to_string();
            if let Ok(i) = text.parse::<i64>() {
                Ok(JsonValue::Number(JsonNumber::from(i)))
            } else if let Ok(u) = text.parse::<u64>() {
                Ok(JsonValue::Number(JsonNumber::from(u)))
            } else {
                Ok(JsonValue::String(text))
            }
        }
        MontyNode::Float(f) => {
            if let Some(num) = JsonNumber::from_f64(*f) {
                Ok(JsonValue::Number(num))
            } else if strict_args {
                Err("non-finite float (NaN/Infinity) cannot be passed to host function".into())
            } else {
                Ok(JsonValue::String(f.to_string()))
            }
        }
        MontyNode::String(s) | MontyNode::Path(s) | MontyNode::Decimal(s) => {
            Ok(JsonValue::String(s.clone()))
        }
        MontyNode::List(ids)
        | MontyNode::Tuple(ids)
        | MontyNode::Set(ids)
        | MontyNode::FrozenSet(ids) => {
            let mut out = Vec::with_capacity(ids.len());
            for &id in ids {
                out.push(object_ref_to_json(
                    unstable::child(val, id),
                    strict_args,
                    depth + 1,
                    budget,
                )?);
            }
            Ok(JsonValue::Array(out))
        }
        MontyNode::NamedTuple {
            field_names,
            values,
            ..
        } => {
            let mut map = JsonMap::with_capacity(field_names.len());
            for (name, &id) in field_names.iter().zip(values.iter()) {
                let item = object_ref_to_json(
                    unstable::child(val, id),
                    strict_args,
                    depth + 1,
                    budget,
                )?;
                map.insert(name.clone(), item);
            }
            Ok(JsonValue::Object(map))
        }
        MontyNode::Dict(pairs) => {
            let mut map = JsonMap::with_capacity(pairs.len());
            for &(k_id, v_id) in pairs {
                let k_ref = unstable::child(val, k_id);
                let key = if let Some(s) = k_ref.as_str() {
                    s.to_owned()
                } else if let Some(i) = k_ref.as_int() {
                    i.to_string()
                } else if let Some(b) = k_ref.as_bool() {
                    b.to_string()
                } else if strict_args {
                    return Err(format!(
                        "dict key must be str/int/bool for host call, got {}",
                        k_ref.type_name()
                    ));
                } else {
                    k_ref.py_repr()
                };
                let v_val = object_ref_to_json(
                    unstable::child(val, v_id),
                    strict_args,
                    depth + 1,
                    budget,
                )?;
                map.insert(key, v_val);
            }
            Ok(JsonValue::Object(map))
        }
        MontyNode::Bytes(bytes) => {
            if strict_args {
                Err("bytes arguments are not supported; pass virtual file paths instead".into())
            } else {
                Ok(JsonValue::String(format!("<bytes len={}>", bytes.len())))
            }
        }
        MontyNode::Date(_)
        | MontyNode::DateTime(_)
        | MontyNode::Time(_)
        | MontyNode::TimeDelta(_)
        | MontyNode::TimeZone(_) => Ok(JsonValue::String(val.py_repr())),
        _ => {
            if strict_args {
                Err(format!(
                    "unsupported argument type '{}' for host function",
                    val.type_name()
                ))
            } else {
                Ok(JsonValue::String(val.py_repr()))
            }
        }
    }
}

fn json_to_monty(val: &JsonValue, depth: usize) -> MontyObject {
    if depth > MAX_CONVERT_DEPTH {
        return MontyObject::none();
    }
    match val {
        JsonValue::Null => MontyObject::none(),
        JsonValue::Bool(b) => MontyObject::bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                MontyObject::int(i)
            } else if let Some(u) = n.as_u64() {
                if let Ok(i) = i64::try_from(u) {
                    MontyObject::int(i)
                } else {
                    MontyObject::float(u as f64)
                }
            } else {
                MontyObject::float(n.as_f64().unwrap_or(0.0))
            }
        }
        JsonValue::String(s) => MontyObject::string(s.clone()),
        JsonValue::Array(items) => {
            MontyObject::list(items.iter().map(|item| json_to_monty(item, depth + 1)))
        }
        JsonValue::Object(map) => MontyObject::dict(
            map.iter()
                .map(|(k, v)| (MontyObject::string(k.clone()), json_to_monty(v, depth + 1))),
        ),
    }
}

#[cfg(windows)]
fn suppress_crash_dialogs() {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
    };
    const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;
    // SAFETY: Process-global error mode flags prevent modal Windows Error Reporting / abort dialogs.
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX | SEM_NOOPENFILEERRORBOX);
    }
}

#[cfg(not(windows))]
fn suppress_crash_dialogs() {}
