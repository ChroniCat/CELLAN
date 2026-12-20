//! Headless sandbox worker runtime (`CELLAN.exe --sandbox-worker`).
//!
//! Runs Monty (`MontyRepl`) inside an isolated zero-filesystem subprocess:
//! - receives NO host mount paths and NEVER touches `std::fs`
//! - delegates ALL `OsCall` operations to the parent host over framed stdio IPC
//! - delegates ALL `HostCall` operations to the parent host over framed stdio IPC
//! - preserves Python globals, functions, and imports across `ParentMsg::Exec` calls
//!   inside a persistent warm session (`ParentMsg::StartSession` ... `ParentMsg::Shutdown`)
//! - supports legacy single-shot `ParentMsg::Start` over the exact same `MontyRepl` loop
//! - installs a panic hook emitting `WorkerMsg::Fatal` before unwinding

use std::collections::HashSet;
use std::io::{self, BufRead, Write};
use std::mem;
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use monty::{MontyRepl, ReplProgress, ReplStartError};
use monty_types::{
    ExcType, ExtFunctionResult, MontyException, MontyObject, NameLookupResult, OsFunctionCall,
    PrintWriter, ResourceTracker,
};
use serde_json::Value as JsonValue;

use super::protocol::{
    CHECKPOINT_IPC_RAW_CHUNK_BYTES, DEFAULT_HOST_FUNCTIONS, ExecRequest, ParentMsg, SandboxStats,
    WorkerMsg, read_frame, write_frame,
};
use super::runtime::{
    Checkpoint, new_repl,
    values::{call_args_to_host_request, host_response_to_ext_result, result_value},
};

const DEFAULT_STDOUT_CAP_BYTES: usize = 64 * 1024;
const MAX_FATAL_MESSAGE_BYTES: usize = 4 * 1024;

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
    let mut repl = new_repl();
    let mut next_call_id = 1u64;

    match first_msg {
        Some(ParentMsg::StartSession) => {
            write_frame(&mut writer, &WorkerMsg::Ready { pid })
                .map_err(|e| format!("failed to write Ready frame: {e}"))?;

            // The next request carries the parent's commit decision. Keep one
            // pre-feed snapshot, so a rejected patch and a Python exception
            // both undo in-place mutations, without replaying any host calls.
            // While the REPL is pristine (zero snippets executed yet), record
            // `Pristine` instead of running `monty::dump`; single-shot runs with
            // `capture_checkpoint == false` skip checkpointing altogether.
            let mut checkpoint = Checkpoint::default();
            let mut repl_pristine = true;
            loop {
                let next_msg = read_frame::<_, ParentMsg>(&mut reader, false)
                    .map_err(|e| format!("failed to read session ParentMsg: {e}"))?;
                let (req, checkpoint_dumps) = match next_msg {
                    Some(ParentMsg::Preflight { code, shadowed }) => {
                        let stats = SandboxStats {
                            worker_pid: Some(pid),
                            ..Default::default()
                        };
                        let report = super::preflight::inspect(&code, shadowed);
                        send_finished(&mut writer, true, report, String::new(), None, stats)?;
                        continue;
                    }
                    Some(ParentMsg::Exec(req)) => {
                        let dumps = if !req.capture_checkpoint {
                            checkpoint.clear();
                            0
                        } else if repl_pristine {
                            checkpoint.mark_pristine();
                            0
                        } else {
                            let bytes = checkpoint.capture_bytes(&repl)?;
                            if offload_checkpoint_to_parent(&bytes, &mut reader, &mut writer)? {
                                checkpoint.mark_offloaded();
                                drop(bytes);
                            } else {
                                checkpoint.store_local(bytes);
                            }
                            1
                        };
                        (req, dumps)
                    }
                    Some(ParentMsg::RollbackAndExec(req)) => {
                        repl = if checkpoint.is_offloaded() {
                            // Release rejected REPL heap BEFORE allocating the restore buffer.
                            drop(repl);
                            let bytes = request_checkpoint_from_parent(&mut reader, &mut writer)?;
                            Checkpoint::restore_from_bytes(&bytes)?
                        } else {
                            checkpoint.restore(repl)?
                        };
                        if !req.capture_checkpoint {
                            checkpoint.clear();
                        }
                        (req, 0)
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
                repl_pristine = false;
                repl = execute_repl_request(
                    repl,
                    req,
                    pid,
                    checkpoint_dumps,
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
                capture_checkpoint: false,
            };
            let _repl = execute_repl_request(
                repl,
                exec_req,
                pid,
                0,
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
        ParentMsg::Preflight { .. } => "Preflight",
        ParentMsg::Exec(_) => "Exec",
        ParentMsg::RollbackAndExec(_) => "RollbackAndExec",
        ParentMsg::Shutdown => "Shutdown",
        ParentMsg::Start(_) => "Start",
        ParentMsg::HostReply { .. } => "HostReply",
        ParentMsg::OsReply { .. } => "OsReply",
        ParentMsg::CheckpointStoreAck { .. } => "CheckpointStoreAck",
        ParentMsg::CheckpointLoadChunk { .. } => "CheckpointLoadChunk",
    }
}

fn offload_checkpoint_to_parent<R: BufRead, W: Write>(
    bytes: &[u8],
    reader: &mut R,
    writer: &mut W,
) -> Result<bool, String> {
    let total_bytes = bytes.len();
    if total_bytes == 0 {
        write_frame(
            writer,
            &WorkerMsg::CheckpointStoreChunk {
                seq: 0,
                total_bytes: 0,
                data_hex: String::new(),
                is_last: true,
            },
        )
        .map_err(|e| format!("failed to send empty checkpoint frame: {e}"))?;
    } else {
        let chunks = bytes.chunks(CHECKPOINT_IPC_RAW_CHUNK_BYTES);
        let chunk_count = chunks.len();
        for (idx, chunk) in chunks.enumerate() {
            write_frame(
                writer,
                &WorkerMsg::CheckpointStoreChunk {
                    seq: idx as u32,
                    total_bytes,
                    data_hex: hex::encode(chunk),
                    is_last: idx + 1 == chunk_count,
                },
            )
            .map_err(|e| format!("failed to send checkpoint chunk {idx}: {e}"))?;
        }
    }
    match read_frame::<_, ParentMsg>(reader, false)
        .map_err(|e| format!("failed to read CheckpointStoreAck: {e}"))?
    {
        Some(ParentMsg::CheckpointStoreAck { accepted }) => Ok(accepted),
        Some(other) => Err(format!(
            "expected CheckpointStoreAck from parent, got {}",
            parent_msg_kind(&other)
        )),
        None => Err("parent closed IPC while acknowledging checkpoint offload".to_owned()),
    }
}

fn request_checkpoint_from_parent<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
) -> Result<Vec<u8>, String> {
    write_frame(writer, &WorkerMsg::CheckpointLoadRequest)
        .map_err(|e| format!("failed to send CheckpointLoadRequest: {e}"))?;
    let mut out = Vec::new();
    let mut expected_total: Option<usize> = None;
    let mut expected_seq = 0u32;
    loop {
        match read_frame::<_, ParentMsg>(reader, false)
            .map_err(|e| format!("failed to read CheckpointLoadChunk: {e}"))?
        {
            Some(ParentMsg::CheckpointLoadChunk {
                seq,
                total_bytes,
                data_hex,
                is_last,
            }) => {
                if seq != expected_seq {
                    return Err(format!(
                        "out-of-order checkpoint chunk: expected {expected_seq}, got {seq}"
                    ));
                }
                if let Some(prev_total) = expected_total {
                    if prev_total != total_bytes {
                        return Err("checkpoint total_bytes changed mid-transfer".to_owned());
                    }
                } else {
                    expected_total = Some(total_bytes);
                    out.reserve(total_bytes);
                }
                let decoded = hex::decode(&data_hex)
                    .map_err(|e| format!("invalid checkpoint chunk hex: {e}"))?;
                if out.len().saturating_add(decoded.len()) > total_bytes {
                    return Err("checkpoint chunk stream exceeded declared total_bytes".to_owned());
                }
                out.extend_from_slice(&decoded);
                expected_seq = expected_seq.saturating_add(1);
                if is_last {
                    if out.len() != total_bytes {
                        return Err(format!(
                            "truncated checkpoint restore: got {} bytes, expected {total_bytes}",
                            out.len()
                        ));
                    }
                    return Ok(out);
                }
            }
            Some(other) => {
                return Err(format!(
                    "expected CheckpointLoadChunk from parent, got {}",
                    parent_msg_kind(&other)
                ));
            }
            None => return Err("parent closed IPC during checkpoint restore".to_owned()),
        }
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
    checkpoint_dumps: usize,
    next_call_id: &mut u64,
    reader: &mut R,
    writer: &mut W,
) -> Result<MontyRepl, String> {
    let started = Instant::now();
    let mut stats = SandboxStats {
        worker_pid: Some(pid),
        checkpoint_dumps,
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
                let value_json = result_value(&value);
                send_finished(writer, true, value_json, stdout, None, stats)?;
                return Ok(repl);
            }
            ReplProgress::NameLookup(lookup) => {
                stats.suspensions += 1;
                if stats.suspensions > max_suspensions {
                    let exc = suspension_limit_exc(max_suspensions);
                    let (repl, err_msg) = finish_abort(lookup.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                    ));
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
                    let (repl, err_msg) = finish_abort(call.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                    ));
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
                                                "parent closed IPC pipe before HostReply".into()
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
                    let (repl, err_msg) = finish_abort(call.abort(
                        exc,
                        PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                    ));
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
                            Some(format!(
                                "OS call cannot be serialized over sandbox IPC: {e}"
                            )),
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
                let (repl, err_msg) = finish_abort(fut.abort(
                    exc,
                    PrintWriter::CollectString(&mut stdout, Some(stdout_cap)),
                ));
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
