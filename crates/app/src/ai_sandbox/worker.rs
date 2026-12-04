//! Headless sandbox worker runtime (`CELLAN.exe --sandbox-worker`).
//!
//! Runs Monty 1.7.0 inside an isolated subprocess with:
//! - strictly read-only `MountTable` mounts (via `fs_guard::ReadOnlyMounts`)
//! - disabled `os.getenv` / `os.environ` / `time.sleep` (`PermissionError`)
//! - blocked unknown module imports (`ModuleNotFoundError`)
//! - capped `PrintWriter::CollectString` output buffer
//! - uncatchable suspension, recursion, memory, and feed-time limits
//! - framed JSON-lines IPC for host function calls over stdin/stdout

use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead, Write};
use std::time::{Instant, SystemTime};

use monty::{MontyRun, RunProgress};
use monty_fs::MountCallOutcome;
use monty_types::unstable::{self, MontyNode};
use monty_types::{
    CallArgs, CompileOptions, DateTimeSource, ExcType, ExtFunctionResult, IMPORT_CALL,
    IMPORT_STUBS_CALL, MontyDate, MontyDateTime, MontyException, MontyObject, NameLookupResult,
    ObjectRef, OsFunctionCall, OsPolicy, PrintWriter, ResourceTracker, SleepMode,
    local_wall_clock,
};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use super::fs_guard::ReadOnlyMounts;
use super::protocol::{
    DEFAULT_HOST_FUNCTIONS, HostRequest, HostResponse, ParentMsg, SandboxStats, WorkerMsg,
    read_frame, write_frame,
};

const MAX_CONVERT_DEPTH: usize = 64;
const MAX_CONVERT_NODES: usize = 250_000;
const DEFAULT_STDOUT_CAP_BYTES: usize = 64 * 1024;

/// Entry point invoked by `main.rs` when launched with `--sandbox-worker`.
///
/// Never touches GUI, `%LOCALAPPDATA%`, or single-instance locks.
#[must_use]
pub fn run_worker_stdio() -> i32 {
    suppress_crash_dialogs();
    let stdin = io::stdin();
    let stdout = io::stdout();
    match run_worker_over_streams(stdin.lock(), stdout.lock()) {
        Ok(()) => 0,
        Err(err) => {
            let _ = writeln!(io::stderr(), "[sandbox-worker] fatal: {err}");
            1
        }
    }
}

/// Runs one complete sandbox execution session over arbitrary buffered streams.
///
/// Used both by `run_worker_stdio()` (real subprocess stdin/stdout) and by
/// `run_sandbox_in_process()` (in-memory pipe streams).
pub fn run_worker_over_streams<R: BufRead, W: Write>(
    mut reader: R,
    mut writer: W,
) -> Result<(), String> {
    let start_req = match read_frame::<_, ParentMsg>(&mut reader, false)
        .map_err(|e| format!("failed to read StartRequest: {e}"))?
    {
        Some(ParentMsg::Start(req)) => req,
        Some(_) => return Err("expected ParentMsg::Start as first message".into()),
        None => return Err("unexpected EOF before ParentMsg::Start".into()),
    };

    let pid = std::process::id();
    write_frame(&mut writer, &WorkerMsg::Ready { pid })
        .map_err(|e| format!("failed to write Ready frame: {e}"))?;

    let started = Instant::now();
    let mut stats = SandboxStats {
        worker_pid: Some(pid),
        ..SandboxStats::default()
    };

    let mut mounts = match ReadOnlyMounts::from_specs(&start_req.input_mounts) {
        Ok(m) => m,
        Err(err) => {
            stats.elapsed_ms = started.elapsed().as_millis() as u64;
            return send_finished(
                &mut writer,
                false,
                JsonValue::Null,
                String::new(),
                Some(err.to_string()),
                stats,
            );
        }
    };

    let allowed_functions: HashSet<String> = if start_req.host_functions.is_empty() {
        DEFAULT_HOST_FUNCTIONS
            .iter()
            .map(|&name| name.to_owned())
            .collect()
    } else {
        start_req.host_functions.into_iter().collect()
    };

    let os_policy = OsPolicy {
        sleep: SleepMode::CallHost,
        ..OsPolicy::default()
    };

    let runner = match MontyRun::new(
        start_req.code,
        "cellan_script.py",
        Vec::new(),
        CompileOptions::default(),
    ) {
        Ok(r) => r.with_os_policy(os_policy),
        Err(exc) => {
            stats.elapsed_ms = started.elapsed().as_millis() as u64;
            return send_finished(
                &mut writer,
                false,
                JsonValue::Null,
                String::new(),
                Some(mounts.sanitize_error(&exc.to_string())),
                stats,
            );
        }
    };

    let monty_limits = start_req.limits.to_monty_resource_limits();
    let max_suspensions = monty_limits.max_suspensions;
    let stdout_cap = if start_req.limits.max_stdout_bytes == 0 {
        DEFAULT_STDOUT_CAP_BYTES
    } else {
        start_req.limits.max_stdout_bytes
    };

    let mut stdout = String::new();
    let tracker = ResourceTracker::new(monty_limits);
    let mut progress = match runner.start(
        Vec::new(),
        tracker,
        PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
    ) {
        Ok(p) => p,
        Err(exc) => {
            stats.elapsed_ms = started.elapsed().as_millis() as u64;
            return send_finished(
                &mut writer,
                false,
                JsonValue::Null,
                mounts.sanitize_error(&stdout),
                Some(mounts.sanitize_error(&exc.to_string())),
                stats,
            );
        }
    };

    let mut next_call_id = 1u64;

    loop {
        match progress {
            RunProgress::Complete(value) => {
                stats.elapsed_ms = started.elapsed().as_millis() as u64;
                let mut budget = MAX_CONVERT_NODES;
                let value_json = object_ref_to_json(value.as_ref(), false, 0, &mut budget)
                    .unwrap_or_else(|_| JsonValue::String(value.py_repr()));
                let sanitized_value = sanitize_json_strings(value_json, &mounts);
                return send_finished(
                    &mut writer,
                    true,
                    sanitized_value,
                    mounts.sanitize_error(&stdout),
                    None,
                    stats,
                );
            }
            RunProgress::NameLookup(lookup) => {
                stats.suspensions += 1;
                if stats.suspensions > max_suspensions {
                    let exc = suspension_limit_exc(max_suspensions);
                    let err = lookup
                        .abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap)))
                        .unwrap_err();
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    return send_finished(
                        &mut writer,
                        false,
                        JsonValue::Null,
                        mounts.sanitize_error(&stdout),
                        Some(mounts.sanitize_error(&err.to_string())),
                        stats,
                    );
                }

                let answer = if allowed_functions.contains(lookup.name.as_str()) {
                    NameLookupResult::Value(MontyObject::function(lookup.name.clone(), None))
                } else {
                    NameLookupResult::Undefined
                };

                progress = match lookup.resume(
                    answer,
                    PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                ) {
                    Ok(next) => next,
                    Err(exc) => {
                        stats.elapsed_ms = started.elapsed().as_millis() as u64;
                        return send_finished(
                            &mut writer,
                            false,
                            JsonValue::Null,
                            mounts.sanitize_error(&stdout),
                            Some(mounts.sanitize_error(&exc.to_string())),
                            stats,
                        );
                    }
                };
            }
            RunProgress::FunctionCall(call) => {
                stats.suspensions += 1;
                stats.host_calls += 1;
                if stats.suspensions > max_suspensions {
                    let exc = suspension_limit_exc(max_suspensions);
                    let err = call
                        .abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap)))
                        .unwrap_err();
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    return send_finished(
                        &mut writer,
                        false,
                        JsonValue::Null,
                        mounts.sanitize_error(&stdout),
                        Some(mounts.sanitize_error(&err.to_string())),
                        stats,
                    );
                }

                let ext_res = if call.object_id.is_some() {
                    ExtFunctionResult::Error(MontyException::new(
                        ExcType::TypeError,
                        Some("host object methods are not supported in CELLAN sandbox".into()),
                    ))
                } else {
                    match call_args_to_host_request(&call.function_name, &call.args) {
                        Err(msg) => ExtFunctionResult::Error(MontyException::new(
                            ExcType::TypeError,
                            Some(msg),
                        )),
                        Ok(op) => {
                            let call_id = next_call_id;
                            next_call_id += 1;
                            write_frame(
                                &mut writer,
                                &WorkerMsg::HostCall { id: call_id, op },
                            )
                            .map_err(|e| format!("failed to send HostCall #{call_id}: {e}"))?;

                            let reply = match read_frame::<_, ParentMsg>(&mut reader, false)
                                .map_err(|e| format!("failed to read HostReply #{call_id}: {e}"))?
                            {
                                Some(ParentMsg::HostReply { id, result }) if id == call_id => {
                                    result
                                }
                                Some(ParentMsg::HostReply { id, .. }) => {
                                    return Err(format!(
                                        "mismatched HostReply id: expected {call_id}, got {id}"
                                    ));
                                }
                                Some(_) => {
                                    return Err("unexpected ParentMsg while waiting for HostReply".into());
                                }
                                None => {
                                    return Err("parent closed IPC pipe before HostReply".into());
                                }
                            };

                            host_response_to_ext_result(reply, &mounts)
                        }
                    }
                };

                progress = match call.resume(
                    ext_res,
                    PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                ) {
                    Ok(next) => next,
                    Err(exc) => {
                        stats.elapsed_ms = started.elapsed().as_millis() as u64;
                        return send_finished(
                            &mut writer,
                            false,
                            JsonValue::Null,
                            mounts.sanitize_error(&stdout),
                            Some(mounts.sanitize_error(&exc.to_string())),
                            stats,
                        );
                    }
                };
            }
            RunProgress::OsCall(call) => {
                stats.suspensions += 1;
                stats.os_calls += 1;
                if stats.suspensions > max_suspensions {
                    let exc = suspension_limit_exc(max_suspensions);
                    let err = call
                        .abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap)))
                        .unwrap_err();
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    return send_finished(
                        &mut writer,
                        false,
                        JsonValue::Null,
                        mounts.sanitize_error(&stdout),
                        Some(mounts.sanitize_error(&err.to_string())),
                        stats,
                    );
                }

                progress = match call.resume_with(
                    PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                    |os_call| handle_sandbox_os_call(os_call, &mut mounts),
                ) {
                    Ok(next) => next,
                    Err(exc) => {
                        stats.elapsed_ms = started.elapsed().as_millis() as u64;
                        return send_finished(
                            &mut writer,
                            false,
                            JsonValue::Null,
                            mounts.sanitize_error(&stdout),
                            Some(mounts.sanitize_error(&exc.to_string())),
                            stats,
                        );
                    }
                };
            }
            RunProgress::ResolveFutures(fut) => {
                let exc = MontyException::new(
                    ExcType::RuntimeError,
                    Some("async futures are not enabled in CELLAN sandbox".into()),
                );
                let err = fut
                    .abort(exc, PrintWriter::CollectString(&mut stdout, Some(stdout_cap)))
                    .unwrap_err();
                stats.elapsed_ms = started.elapsed().as_millis() as u64;
                return send_finished(
                    &mut writer,
                    false,
                    JsonValue::Null,
                    mounts.sanitize_error(&stdout),
                    Some(mounts.sanitize_error(&err.to_string())),
                    stats,
                );
            }
        }
    }
}

fn handle_sandbox_os_call(os_call: OsFunctionCall, mounts: &mut ReadOnlyMounts) -> ExtFunctionResult {
    match os_call {
        OsFunctionCall::Import(_) => ExtFunctionResult::NotFound(IMPORT_CALL.to_owned()),
        OsFunctionCall::ImportStubs(_) => ExtFunctionResult::NotFound(IMPORT_STUBS_CALL.to_owned()),
        OsFunctionCall::GetTypeHints(_) => ExtFunctionResult::Return(MontyObject::dict([])),
        OsFunctionCall::Getenv(_) | OsFunctionCall::GetEnviron => {
            ExtFunctionResult::Error(MontyException::new(
                ExcType::PermissionError,
                Some("environment access is disabled in CELLAN sandbox".into()),
            ))
        }
        OsFunctionCall::Sleep(_)
        | OsFunctionCall::SystemSleep(_)
        | OsFunctionCall::AsyncSleep(_)
        | OsFunctionCall::AsyncSystemSleep(_) => ExtFunctionResult::Error(MontyException::new(
            ExcType::PermissionError,
            Some("sleep is disabled in CELLAN sandbox".into()),
        )),
        OsFunctionCall::Urandom(args) => {
            const MAX_URANDOM_BYTES: u64 = 65_536;
            if args.size > MAX_URANDOM_BYTES {
                return ExtFunctionResult::Error(MontyException::new(
                    ExcType::ValueError,
                    Some(format!(
                        "os.urandom size ({}) exceeds sandbox limit ({MAX_URANDOM_BYTES} bytes)",
                        args.size
                    )),
                ));
            }
            let mut buf = vec![0u8; args.size as usize];
            match getrandom::fill(&mut buf) {
                Ok(()) => ExtFunctionResult::Return(MontyObject::bytes(buf)),
                Err(err) => ExtFunctionResult::Error(MontyException::new(
                    ExcType::OSError,
                    Some(format!("failed to read entropy: {err}")),
                )),
            }
        }
        OsFunctionCall::Time(_) => {
            let secs = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0.0, |d| d.as_secs_f64());
            ExtFunctionResult::Return(MontyObject::float(secs))
        }
        OsFunctionCall::DateToday => match DateTimeSource::System.read() {
            Some(dt) => ExtFunctionResult::Return(MontyObject::date(MontyDate {
                year: i32::from(dt.year()),
                month: dt.month().max(1) as u8,
                day: dt.day().max(1) as u8,
            })),
            None => ExtFunctionResult::Error(MontyException::new(
                ExcType::OSError,
                Some("system clock unavailable".into()),
            )),
        },
        OsFunctionCall::DateTimeNow(tz) => {
            let Some(utc) = DateTimeSource::System.read() else {
                return ExtFunctionResult::Error(MontyException::new(
                    ExcType::OSError,
                    Some("system clock unavailable".into()),
                ));
            };
            let (offset_seconds, timezone_name) = match tz {
                Some(z) => (Some(z.offset_seconds), z.name),
                None => (None, None),
            };
            let Some(local) = local_wall_clock(utc, offset_seconds.unwrap_or(0)) else {
                return ExtFunctionResult::Error(MontyException::new(
                    ExcType::OverflowError,
                    Some("datetime out of range".into()),
                ));
            };
            ExtFunctionResult::Return(MontyObject::datetime(MontyDateTime {
                year: i32::from(local.year()),
                month: local.month().max(1) as u8,
                day: local.day().max(1) as u8,
                hour: local.hour().max(0) as u8,
                minute: local.minute().max(0) as u8,
                second: local.second().max(0) as u8,
                microsecond: (local.subsec_nanosecond().max(0) as u32) / 1_000,
                offset_seconds,
                timezone_name,
            }))
        }
        other => match mounts.handle_os_call(other) {
            MountCallOutcome::Handled(Ok(obj)) => ExtFunctionResult::Return(obj),
            MountCallOutcome::Handled(Err(err)) => {
                ExtFunctionResult::Error(sanitize_monty_exception(err.into_exception(), mounts))
            }
            MountCallOutcome::NotHandled(unhandled) => match unhandled.no_handler_result() {
                ExtFunctionResult::Error(exc) => {
                    ExtFunctionResult::Error(sanitize_monty_exception(exc, mounts))
                }
                other_res => other_res,
            },
        },
    }
}

fn sanitize_monty_exception(exc: MontyException, mounts: &ReadOnlyMounts) -> MontyException {
    let sanitized_msg = exc.message().map(|m| mounts.sanitize_error(m));
    MontyException::new(exc.exc_type(), sanitized_msg)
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
    write_frame(
        writer,
        &WorkerMsg::Finished {
            ok,
            value_json,
            stdout,
            error,
            stats,
        },
    )
    .map_err(|e| format!("failed to write Finished frame: {e}"))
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

fn host_response_to_ext_result(resp: HostResponse, mounts: &ReadOnlyMounts) -> ExtFunctionResult {
    match resp {
        HostResponse::Ok { value } => ExtFunctionResult::Return(json_to_monty(&value, 0)),
        HostResponse::Err { exc_type, message } => ExtFunctionResult::Error(MontyException::new(
            exc_type.into_exc_type(),
            Some(mounts.sanitize_error(&message)),
        )),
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

fn sanitize_json_strings(val: JsonValue, mounts: &ReadOnlyMounts) -> JsonValue {
    match val {
        JsonValue::String(s) => JsonValue::String(mounts.sanitize_error(&s)),
        JsonValue::Array(items) => JsonValue::Array(
            items
                .into_iter()
                .map(|v| sanitize_json_strings(v, mounts))
                .collect(),
        ),
        JsonValue::Object(map) => JsonValue::Object(
            map.into_iter()
                .map(|(k, v)| (mounts.sanitize_error(&k), sanitize_json_strings(v, mounts)))
                .collect(),
        ),
        other => other,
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
