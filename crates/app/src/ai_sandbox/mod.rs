//! Subprocess-isolated Python sandbox for CELLAN's built-in AI assistant.
//!
//! Spawns `CELLAN.exe --sandbox-worker` (with `CREATE_NO_WINDOW` and a Windows
//! Job Object enforcing `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` +
//! `JOB_OBJECT_LIMIT_PROCESS_MEMORY` + `ActiveProcessLimit = 1`), communicates
//! over bounded framed JSON-lines stdio pipes, and supports instant cancellation
//! and wall-clock deadline enforcement with zero orphan processes.

mod filtered_formulas;
pub mod fs_guard;
pub mod host_ops;
pub mod io_helpers;
pub mod protocol;
pub mod worker;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value as JsonValue;

#[allow(unused_imports)]
pub use fs_guard::{
    ALLOWED_OUTPUT_EXTS, CreateOnlyOutputDir, CreatedOutputFile, GuardError, OutputDirSpec,
    ReadOnlyMounts, VirtualFileEntry, mount_specs_from_paths, virtual_path_for_mount,
};
#[allow(unused_imports)]
pub use protocol::{
    DEFAULT_HOST_FUNCTIONS, DEFAULT_IDLE_TIMEOUT_MS, HostExcType, HostRequest, HostResponse,
    MountSpec, SANDBOX_WORKER_FLAG, SandboxLimits, SandboxProgress, SandboxProgressSnapshot,
    SandboxStats,
};
pub use worker::run_worker_stdio;

use protocol::{ParentMsg, StartRequest, WorkerMsg, read_frame, write_frame};

const MAX_CODE_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_CAPTURE_BYTES: usize = 16 * 1024;
const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(20);

const KILL_NONE: u8 = 0;
const KILL_CANCELLED: u8 = 1;
const KILL_WALL_TIMEOUT: u8 = 2;
const KILL_IDLE_TIMEOUT: u8 = 3;
const KILL_OOM: u8 = 4;

fn record_kill_reason(slot: &AtomicU8, reason: u8) {
    let _ = slot.compare_exchange(KILL_NONE, reason, Ordering::SeqCst, Ordering::SeqCst);
}

#[cfg(test)]
const TEST_WORKER_ENV: &str = "CELLAN_SANDBOX_TEST_WORKER";

/// Configuration for one sandbox script execution.
#[derive(Debug, Clone)]
pub struct SandboxConfig {
    pub code: String,
    pub input_mounts: Vec<MountSpec>,
    pub output_dir: Option<OutputDirSpec>,
    pub limits: SandboxLimits,
    /// Optional live progress tracker & activity heartbeat shared between the
    /// sandbox runner/watchdog, host bridge, and UI thread.
    pub progress: Option<Arc<SandboxProgress>>,
    /// Optional worker executable override (e.g. pointing to a built release `CELLAN.exe`).
    /// When `None`, production spawns `current_exe() --sandbox-worker`, while `#[cfg(test)]`
    /// spawns a real child process via the built-in test worker trampoline.
    pub worker_exe: Option<PathBuf>,
    /// Optional CLI argument override for the worker process. When empty, defaults to
    /// `["--sandbox-worker"]` (or the test trampoline arguments in `#[cfg(test)]` when
    /// `worker_exe` is `None`).
    pub worker_args: Vec<String>,
}

impl SandboxConfig {
    #[must_use]
    pub fn new(code: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            input_mounts: Vec::new(),
            output_dir: None,
            limits: SandboxLimits::default(),
            progress: None,
            worker_exe: None,
            worker_args: Vec::new(),
        }
    }
}

/// Thread-safe cooperative/preemptive cancellation token shared between UI and runner.
#[derive(Debug, Clone, Default)]
pub struct SandboxCancel(Arc<AtomicBool>);

impl SandboxCancel {
    #[must_use]
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

/// Host callback interface implemented inside the parent CELLAN process.
pub trait SandboxHost {
    /// Names of host functions registered in the sandbox global namespace.
    fn exported_functions(&self) -> Vec<String> {
        DEFAULT_HOST_FUNCTIONS
            .iter()
            .map(|&name| name.to_owned())
            .collect()
    }

    /// Executes one host function call requested by the sandboxed Python script.
    fn handle_call(&mut self, req: HostRequest) -> HostResponse;
}

/// Successful outcome of a sandboxed Python execution.
#[derive(Debug, Clone)]
pub struct SandboxResult {
    pub value: JsonValue,
    pub stdout: String,
    pub stats: SandboxStats,
}

/// Distinguishes why a sandbox execution timed out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeoutKind {
    /// Total end-to-end wall-clock timeout (`wall_timeout_ms`) exceeded.
    Wall,
    /// Idle/inactivity timeout (`idle_timeout_ms`) exceeded without worker IPC or host progress.
    Idle,
    /// Single Python compute feed timeout (`max_feed_duration_ms`) exceeded.
    Feed,
}

/// Failure outcomes of a sandboxed Python execution.
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum SandboxError {
    Cancelled,
    Timeout {
        elapsed_ms: u64,
        stdout: String,
        kind: TimeoutKind,
    },
    MemoryLimitExceeded {
        message: String,
        stdout: String,
        stats: SandboxStats,
    },
    ScriptError {
        message: String,
        stdout: String,
        stats: SandboxStats,
    },
    InvalidConfig(String),
    WorkerFailed {
        message: String,
        stdout: String,
        stats: SandboxStats,
    },
}

impl SandboxError {
    #[must_use]
    pub fn stdout(&self) -> &str {
        match self {
            Self::Cancelled | Self::InvalidConfig(_) => "",
            Self::Timeout { stdout, .. }
            | Self::MemoryLimitExceeded { stdout, .. }
            | Self::ScriptError { stdout, .. }
            | Self::WorkerFailed { stdout, .. } => stdout,
        }
    }

    #[must_use]
    pub fn user_message(&self) -> String {
        match self {
            Self::Cancelled => "Python 沙箱执行已取消。".into(),
            Self::Timeout {
                elapsed_ms, kind, ..
            } => match kind {
                TimeoutKind::Idle => format!(
                    "Python 沙箱长时间无响应（空闲超时，总耗时 {elapsed_ms} ms），子进程已安全终止。"
                ),
                TimeoutKind::Wall => format!(
                    "Python 沙箱执行超过总时长上限（已耗时 {elapsed_ms} ms），子进程已安全终止。"
                ),
                TimeoutKind::Feed => format!(
                    "Python 沙箱单步计算超时（已耗时 {elapsed_ms} ms），子进程已安全终止。"
                ),
            },
            Self::MemoryLimitExceeded { message, .. } => message.clone(),
            Self::ScriptError { message, .. } => message.clone(),
            Self::InvalidConfig(msg) => format!("沙箱配置无效：{msg}"),
            Self::WorkerFailed { message, .. } => format!("Python 沙箱子进程异常结束：{message}"),
        }
    }
}

impl fmt::Display for SandboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => write!(f, "Cancelled: sandbox execution was cancelled"),
            Self::Timeout {
                elapsed_ms, kind, ..
            } => match kind {
                TimeoutKind::Idle => write!(
                    f,
                    "TimeoutError: sandbox idle timeout exceeded without worker/host activity (elapsed {elapsed_ms} ms)"
                ),
                TimeoutKind::Wall => write!(
                    f,
                    "TimeoutError: sandbox wall-clock time limit exceeded ({elapsed_ms} ms)"
                ),
                TimeoutKind::Feed => write!(
                    f,
                    "TimeoutError: Python feed execution time limit exceeded ({elapsed_ms} ms)"
                ),
            },
            Self::MemoryLimitExceeded { message, .. } => write!(f, "{message}"),
            Self::ScriptError { message, .. } => write!(f, "{message}"),
            Self::InvalidConfig(msg) => write!(f, "InvalidConfig: {msg}"),
            Self::WorkerFailed { message, .. } => write!(f, "WorkerFailed: {message}"),
        }
    }
}

impl std::error::Error for SandboxError {}

/// Executes `config.code` inside an isolated `--sandbox-worker` OS subprocess.
///
/// On Windows, the child runs with `CREATE_NO_WINDOW` and is confined inside a
/// Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` +
/// `JOB_OBJECT_LIMIT_PROCESS_MEMORY` + `ActiveProcessLimit = 1`) before any
/// Python code begins executing.
pub fn run_sandbox_subprocess(
    config: &SandboxConfig,
    host: &mut dyn SandboxHost,
    cancel: &SandboxCancel,
) -> Result<SandboxResult, SandboxError> {
    validate_config(config)?;
    if cancel.is_cancelled() {
        return Err(SandboxError::Cancelled);
    }

    let started = Instant::now();
    let wall_timeout = Duration::from_millis(config.limits.wall_timeout_ms.max(50));
    let idle_timeout_ms = if config.limits.idle_timeout_ms == 0 {
        None
    } else {
        Some(config.limits.idle_timeout_ms.max(50))
    };
    let progress = config
        .progress
        .clone()
        .unwrap_or_else(|| Arc::new(SandboxProgress::new()));
    progress.touch_activity();
    let (exe_path, worker_args, is_test_trampoline) = resolve_worker_command(config)?;

    let mut cmd = Command::new(&exe_path);
    cmd.args(&worker_args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Defense-in-depth: strip parent credentials / user profile env vars from the worker.
    cmd.env_clear();
    for safe_key in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP"] {
        if let Some(val) = std::env::var_os(safe_key) {
            cmd.env(safe_key, val);
        }
    }
    #[cfg(test)]
    if is_test_trampoline {
        cmd.env(TEST_WORKER_ENV, "1");
    }
    #[cfg(not(test))]
    let _ = is_test_trampoline;

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| {
        SandboxError::WorkerFailed {
            message: format!("failed to spawn sandbox worker: {e}"),
            stdout: String::new(),
            stats: SandboxStats::default(),
        }
    })?;
    let child_pid = child.id();

    let guard = match ProcessGuard::attach(&child, config.limits.max_process_memory_bytes) {
        Ok(g) => Arc::new(g),
        Err(msg) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(SandboxError::WorkerFailed {
                message: msg,
                stdout: String::new(),
                stats: SandboxStats {
                    worker_pid: Some(child_pid),
                    ..SandboxStats::default()
                },
            });
        }
    };

    let mut child_stdin = child.stdin.take().ok_or_else(|| SandboxError::WorkerFailed {
        message: "sandbox worker stdin pipe missing".into(),
        stdout: String::new(),
        stats: SandboxStats {
            worker_pid: Some(child_pid),
            ..SandboxStats::default()
        },
    })?;
    let child_stdout = child.stdout.take().ok_or_else(|| SandboxError::WorkerFailed {
        message: "sandbox worker stdout pipe missing".into(),
        stdout: String::new(),
        stats: SandboxStats {
            worker_pid: Some(child_pid),
            ..SandboxStats::default()
        },
    })?;
    let child_stderr = child.stderr.take();

    // Drain stderr concurrently (bounded capture) so child can never block on stderr writes.
    let stderr_handle = thread::Builder::new()
        .name("ai-sandbox-stderr".into())
        .spawn(move || capture_bounded_stderr(child_stderr))
        .ok();

    // Start watchdog thread to immediately terminate the worker on cancel, wall-clock timeout,
    // idle timeout, or OS kernel Job Object memory-limit violation (uncatchable even by
    // `except BaseException`).
    let done_flag = Arc::new(AtomicBool::new(false));
    let kill_reason = Arc::new(AtomicU8::new(KILL_NONE));
    progress.touch_activity();
    let watchdog_handle = spawn_watchdog(
        Arc::clone(&guard),
        cancel.clone(),
        started,
        wall_timeout,
        idle_timeout_ms,
        Arc::clone(&progress),
        Arc::clone(&done_flag),
        Arc::clone(&kill_reason),
    );

    let start_req = build_start_request(config, host);
    let mut reader = BufReader::new(child_stdout);

    let ipc_outcome: Result<Result<SandboxResult, SandboxError>, io::Error> = (|| {
        write_frame(&mut child_stdin, &ParentMsg::Start(start_req))?;

        // Read initial Ready handshake (skipping any tiny preamble such as libtest header).
        let worker_pid = match read_frame::<_, WorkerMsg>(&mut reader, true)? {
            Some(WorkerMsg::Ready { pid }) => {
                progress.touch_activity();
                pid
            }
            Some(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected WorkerMsg::Ready handshake",
                ));
            }
            None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "worker exited before Ready")),
        };

        // Main lockstep HostCall <-> HostReply loop.
        loop {
            if cancel.is_cancelled() {
                record_kill_reason(&kill_reason, KILL_CANCELLED);
                guard.terminate();
                return Ok(Err(SandboxError::Cancelled));
            }
            if started.elapsed() >= wall_timeout {
                record_kill_reason(&kill_reason, KILL_WALL_TIMEOUT);
                guard.terminate();
                return Ok(Err(SandboxError::Timeout {
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stdout: String::new(),
                    kind: TimeoutKind::Wall,
                }));
            }
            if idle_timeout_ms.is_some_and(|lim| progress.idle_elapsed_ms() >= lim) {
                record_kill_reason(&kill_reason, KILL_IDLE_TIMEOUT);
                guard.terminate();
                return Ok(Err(SandboxError::Timeout {
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stdout: String::new(),
                    kind: TimeoutKind::Idle,
                }));
            }

            let Some(msg) = read_frame::<_, WorkerMsg>(&mut reader, false)? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "worker terminated before sending Finished",
                ));
            };

            match msg {
                WorkerMsg::HostCall { id, op } => {
                    progress.inc_host_calls();
                    if cancel.is_cancelled() {
                        record_kill_reason(&kill_reason, KILL_CANCELLED);
                        guard.terminate();
                        return Ok(Err(SandboxError::Cancelled));
                    }
                    let reply = host.handle_call(op);
                    if cancel.is_cancelled() {
                        record_kill_reason(&kill_reason, KILL_CANCELLED);
                        guard.terminate();
                        return Ok(Err(SandboxError::Cancelled));
                    }
                    let reason = kill_reason.load(Ordering::SeqCst);
                    if reason == KILL_IDLE_TIMEOUT {
                        return Ok(Err(SandboxError::Timeout {
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            stdout: String::new(),
                            kind: TimeoutKind::Idle,
                        }));
                    }
                    if reason == KILL_WALL_TIMEOUT || started.elapsed() >= wall_timeout {
                        record_kill_reason(&kill_reason, KILL_WALL_TIMEOUT);
                        guard.terminate();
                        return Ok(Err(SandboxError::Timeout {
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            stdout: String::new(),
                            kind: TimeoutKind::Wall,
                        }));
                    }
                    progress.touch_activity();
                    write_frame(&mut child_stdin, &ParentMsg::HostReply { id, result: reply })?;
                }
                WorkerMsg::Finished {
                    ok,
                    value_json,
                    stdout,
                    error,
                    mut stats,
                } => {
                    progress.touch_activity();
                    stats.worker_pid = Some(worker_pid);
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    stats.peak_process_memory_bytes = guard.peak_memory_bytes();
                    // Check kernel Job Object OOM notifications even if Python tried to swallow
                    // a catchable MemoryError via `try: ... except BaseException: pass`.
                    guard.drain_oom_events();
                    let mem_limit = config.limits.max_process_memory_bytes;
                    let hit_os_mem_limit = guard.is_oom_violated()
                        || kill_reason.load(Ordering::SeqCst) == KILL_OOM
                        || (mem_limit > 0
                            && stats
                                .peak_process_memory_bytes
                                .is_some_and(|peak| peak >= mem_limit));
                    if hit_os_mem_limit {
                        let limit_mb = (mem_limit / (1024 * 1024)).max(1);
                        return Ok(Err(SandboxError::MemoryLimitExceeded {
                            message: format!(
                                "MemoryError: 沙箱子进程超出内存上限（{limit_mb} MB），已安全终止，不影响 CELLAN 主程序"
                            ),
                            stdout,
                            stats,
                        }));
                    }
                    return Ok(classify_finished(ok, value_json, stdout, error, stats));
                }
                WorkerMsg::Ready { .. } => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "unexpected duplicate WorkerMsg::Ready",
                    ));
                }
            }
        }
    })();

    // Close stdin so worker cannot block on reads, stop watchdog, and reap child cleanly.
    drop(child_stdin);
    drop(reader);
    stop_watchdog(&done_flag, &guard, watchdog_handle);

    guard.drain_oom_events();
    let oom_violated = guard.is_oom_violated();
    let peak_mem = guard.peak_memory_bytes();
    let exit_status = reap_child(&mut child, &guard);
    let captured_stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    // Release Job Object handle after child has been reaped.
    drop(guard);

    match ipc_outcome {
        Ok(res) => res,
        Err(io_err) => {
            let reason = kill_reason.load(Ordering::SeqCst);
            if reason == KILL_CANCELLED || cancel.is_cancelled() {
                return Err(SandboxError::Cancelled);
            }
            let elapsed_ms = started.elapsed().as_millis() as u64;
            if reason == KILL_IDLE_TIMEOUT {
                return Err(SandboxError::Timeout {
                    elapsed_ms,
                    stdout: String::new(),
                    kind: TimeoutKind::Idle,
                });
            }
            if reason == KILL_WALL_TIMEOUT
                || (reason != KILL_OOM && !oom_violated && started.elapsed() >= wall_timeout)
            {
                return Err(SandboxError::Timeout {
                    elapsed_ms,
                    stdout: String::new(),
                    kind: TimeoutKind::Wall,
                });
            }

            let stats = SandboxStats {
                elapsed_ms,
                worker_pid: Some(child_pid),
                peak_process_memory_bytes: peak_mem,
                ..SandboxStats::default()
            };

            let exit_code = exit_status.and_then(|s| s.code());
            if reason == KILL_OOM
                || oom_violated
                || is_process_oom(
                    exit_code,
                    &captured_stderr,
                    peak_mem,
                    config.limits.max_process_memory_bytes,
                )
            {
                let limit_mb = (config.limits.max_process_memory_bytes / (1024 * 1024)).max(1);
                return Err(SandboxError::MemoryLimitExceeded {
                    message: format!(
                        "MemoryError: 沙箱子进程超出内存上限（{limit_mb} MB），已安全终止，不影响 CELLAN 主程序"
                    ),
                    stdout: String::new(),
                    stats,
                });
            }

            let detail = if !captured_stderr.trim().is_empty() {
                format!("{io_err}; stderr: {}", captured_stderr.trim())
            } else if let Some(code) = exit_code {
                format!("{io_err} (exit code {code})")
            } else {
                io_err.to_string()
            };
            Err(SandboxError::WorkerFailed {
                message: detail,
                stdout: String::new(),
                stats,
            })
        }
    }
}

/// Runs the exact same worker + IPC protocol in-process over in-memory byte pipes
/// on a helper thread (no child OS process spawned). Useful for lightweight unit tests.
#[allow(dead_code)]
pub fn run_sandbox_in_process(
    config: &SandboxConfig,
    host: &mut dyn SandboxHost,
    cancel: &SandboxCancel,
) -> Result<SandboxResult, SandboxError> {
    validate_config(config)?;
    if cancel.is_cancelled() {
        return Err(SandboxError::Cancelled);
    }

    let started = Instant::now();
    let wall_timeout = Duration::from_millis(config.limits.wall_timeout_ms.max(50));
    let idle_timeout_ms = if config.limits.idle_timeout_ms == 0 {
        None
    } else {
        Some(config.limits.idle_timeout_ms.max(50))
    };
    let progress = config
        .progress
        .clone()
        .unwrap_or_else(|| Arc::new(SandboxProgress::new()));
    progress.touch_activity();
    let (p2w_tx, p2w_rx) = memory_pipe();
    let (w2p_tx, w2p_rx) = memory_pipe();

    let worker_handle = thread::Builder::new()
        .name("ai-sandbox-inproc-worker".into())
        .spawn(move || worker::run_worker_over_streams(BufReader::new(p2w_rx), w2p_tx))
        .map_err(|e| SandboxError::WorkerFailed {
            message: format!("failed to spawn in-process worker thread: {e}"),
            stdout: String::new(),
            stats: SandboxStats::default(),
        })?;

    let mut parent_writer = p2w_tx;
    let mut parent_reader = BufReader::new(w2p_rx);
    let start_req = build_start_request(config, host);

    let outcome = (|| -> Result<SandboxResult, SandboxError> {
        write_frame(&mut parent_writer, &ParentMsg::Start(start_req)).map_err(|e| {
            SandboxError::WorkerFailed {
                message: e.to_string(),
                stdout: String::new(),
                stats: SandboxStats::default(),
            }
        })?;

        match read_frame::<_, WorkerMsg>(&mut parent_reader, false) {
            Ok(Some(WorkerMsg::Ready { .. })) => {
                progress.touch_activity();
            }
            Ok(_) => {
                return Err(SandboxError::WorkerFailed {
                    message: "expected Ready from in-process worker".into(),
                    stdout: String::new(),
                    stats: SandboxStats::default(),
                });
            }
            Err(e) => {
                return Err(SandboxError::WorkerFailed {
                    message: e.to_string(),
                    stdout: String::new(),
                    stats: SandboxStats::default(),
                });
            }
        }

        loop {
            if cancel.is_cancelled() {
                return Err(SandboxError::Cancelled);
            }
            if started.elapsed() >= wall_timeout {
                return Err(SandboxError::Timeout {
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stdout: String::new(),
                    kind: TimeoutKind::Wall,
                });
            }
            if idle_timeout_ms.is_some_and(|lim| progress.idle_elapsed_ms() >= lim) {
                return Err(SandboxError::Timeout {
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stdout: String::new(),
                    kind: TimeoutKind::Idle,
                });
            }

            let msg = match read_frame::<_, WorkerMsg>(&mut parent_reader, false) {
                Ok(Some(m)) => m,
                Ok(None) => {
                    return Err(SandboxError::WorkerFailed {
                        message: "in-process worker ended without Finished".into(),
                        stdout: String::new(),
                        stats: SandboxStats::default(),
                    });
                }
                Err(e) => {
                    return Err(SandboxError::WorkerFailed {
                        message: e.to_string(),
                        stdout: String::new(),
                        stats: SandboxStats::default(),
                    });
                }
            };

            match msg {
                WorkerMsg::HostCall { id, op } => {
                    progress.inc_host_calls();
                    let reply = host.handle_call(op);
                    progress.touch_activity();
                    write_frame(&mut parent_writer, &ParentMsg::HostReply { id, result: reply })
                        .map_err(|e| SandboxError::WorkerFailed {
                            message: e.to_string(),
                            stdout: String::new(),
                            stats: SandboxStats::default(),
                        })?;
                }
                WorkerMsg::Finished {
                    ok,
                    value_json,
                    stdout,
                    error,
                    mut stats,
                } => {
                    progress.touch_activity();
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    return classify_finished(ok, value_json, stdout, error, stats);
                }
                WorkerMsg::Ready { .. } => {
                    return Err(SandboxError::WorkerFailed {
                        message: "duplicate Ready frame".into(),
                        stdout: String::new(),
                        stats: SandboxStats::default(),
                    });
                }
            }
        }
    })();

    drop(parent_writer);
    drop(parent_reader);
    let _ = worker_handle.join();
    outcome
}

fn validate_config(config: &SandboxConfig) -> Result<(), SandboxError> {
    if config.code.len() > MAX_CODE_BYTES {
        return Err(SandboxError::InvalidConfig(format!(
            "script exceeds maximum allowed size ({MAX_CODE_BYTES} bytes)"
        )));
    }
    Ok(())
}

fn build_start_request(config: &SandboxConfig, host: &dyn SandboxHost) -> StartRequest {
    StartRequest {
        code: config.code.clone(),
        input_mounts: config.input_mounts.clone(),
        has_output_dir: config.output_dir.is_some(),
        limits: config.limits.clone(),
        host_functions: host.exported_functions(),
    }
}

fn classify_finished(
    ok: bool,
    value_json: JsonValue,
    stdout: String,
    error: Option<String>,
    stats: SandboxStats,
) -> Result<SandboxResult, SandboxError> {
    if ok {
        return Ok(SandboxResult {
            value: value_json,
            stdout,
            stats,
        });
    }
    let message = error.unwrap_or_else(|| "unknown sandbox execution error".into());
    if message.contains("MemoryError") || message.contains("memory limit exceeded") {
        Err(SandboxError::MemoryLimitExceeded {
            message,
            stdout,
            stats,
        })
    } else if message.contains("time limit exceeded") {
        Err(SandboxError::Timeout {
            elapsed_ms: stats.elapsed_ms,
            stdout,
            kind: TimeoutKind::Feed,
        })
    } else {
        Err(SandboxError::ScriptError {
            message,
            stdout,
            stats,
        })
    }
}

fn resolve_worker_command(config: &SandboxConfig) -> Result<(PathBuf, Vec<String>, bool), SandboxError> {
    if let Some(exe) = &config.worker_exe {
        let args = if config.worker_args.is_empty() {
            vec![SANDBOX_WORKER_FLAG.to_owned()]
        } else {
            config.worker_args.clone()
        };
        return Ok((exe.clone(), args, false));
    }

    let current = std::env::current_exe().map_err(|e| SandboxError::WorkerFailed {
        message: format!("failed to locate current executable: {e}"),
        stdout: String::new(),
        stats: SandboxStats::default(),
    })?;

    if !config.worker_args.is_empty() {
        return Ok((current, config.worker_args.clone(), false));
    }

    #[cfg(test)]
    {
        Ok((
            current,
            vec![
                "--exact".to_owned(),
                "ai_sandbox::sandbox_worker_test_trampoline".to_owned(),
                "--ignored".to_owned(),
                "--nocapture".to_owned(),
                "--test-threads=1".to_owned(),
            ],
            true,
        ))
    }

    #[cfg(not(test))]
    {
        Ok((current, vec![SANDBOX_WORKER_FLAG.to_owned()], false))
    }
}

fn is_process_oom(
    exit_code: Option<i32>,
    stderr: &str,
    peak_memory_bytes: Option<usize>,
    limit_bytes: usize,
) -> bool {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("memory allocation")
        || lower.contains("out of memory")
        || lower.contains("memoryerror")
        || lower.contains("oom")
    {
        return true;
    }

    const STATUS_NO_MEMORY: i32 = 0xC000_0017u32 as i32;
    const STATUS_STACK_BUFFER_OVERRUN: i32 = 0xC000_0409u32 as i32;
    const STATUS_STACK_OVERFLOW: i32 = 0xC000_00FDu32 as i32;
    const STATUS_ACCESS_VIOLATION: i32 = 0xC000_0005u32 as i32;

    if matches!(
        exit_code,
        Some(code) if code == monty_types::OOM_EXIT_CODE || code == STATUS_NO_MEMORY
    ) {
        return true;
    }

    if limit_bytes > 0 {
        if let Some(peak) = peak_memory_bytes {
            // Peak commit >= 75% of hard Job limit, or >= 45% alongside an allocator abort code.
            if peak.saturating_mul(4) >= limit_bytes.saturating_mul(3) {
                return true;
            }
            let is_abort_code = matches!(
                exit_code,
                Some(STATUS_STACK_BUFFER_OVERRUN | STATUS_STACK_OVERFLOW | STATUS_ACCESS_VIOLATION | 3 | 101)
            );
            if is_abort_code && peak.saturating_mul(100) >= limit_bytes.saturating_mul(45) {
                return true;
            }
        }
    }

    false
}

fn capture_bounded_stderr(stderr: Option<std::process::ChildStderr>) -> String {
    let Some(mut pipe) = stderr else {
        return String::new();
    };
    let mut captured = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if captured.len() < MAX_STDERR_CAPTURE_BYTES {
                    let take = (MAX_STDERR_CAPTURE_BYTES - captured.len()).min(n);
                    captured.extend_from_slice(&chunk[..take]);
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&captured).into_owned()
}

#[allow(clippy::too_many_arguments)]
fn spawn_watchdog(
    guard: Arc<ProcessGuard>,
    cancel: SandboxCancel,
    started: Instant,
    wall_timeout: Duration,
    idle_timeout_ms: Option<u64>,
    progress: Arc<SandboxProgress>,
    done_flag: Arc<AtomicBool>,
    kill_reason: Arc<AtomicU8>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("ai-sandbox-watchdog".into())
        .spawn(move || {
            while !done_flag.load(Ordering::SeqCst) {
                if cancel.is_cancelled() {
                    record_kill_reason(&kill_reason, KILL_CANCELLED);
                    guard.terminate();
                    break;
                }
                if started.elapsed() >= wall_timeout {
                    record_kill_reason(&kill_reason, KILL_WALL_TIMEOUT);
                    guard.terminate();
                    break;
                }
                if let Some(idle_lim_ms) = idle_timeout_ms {
                    if progress.idle_elapsed_ms() >= idle_lim_ms {
                        record_kill_reason(&kill_reason, KILL_IDLE_TIMEOUT);
                        guard.terminate();
                        break;
                    }
                }
                let wall_remaining = wall_timeout.saturating_sub(started.elapsed());
                let mut wait = wall_remaining.min(WATCHDOG_POLL_INTERVAL);
                if let Some(idle_lim_ms) = idle_timeout_ms {
                    let idle_remaining_ms = idle_lim_ms.saturating_sub(progress.idle_elapsed_ms());
                    wait = wait.min(Duration::from_millis(idle_remaining_ms));
                }
                let wait = wait.max(Duration::from_millis(1));
                match guard.wait_for_job_event(wait) {
                    JobWaitOutcome::MemoryLimitExceeded => {
                        record_kill_reason(&kill_reason, KILL_OOM);
                        guard.terminate();
                        break;
                    }
                    JobWaitOutcome::Stopped => break,
                    JobWaitOutcome::Timeout | JobWaitOutcome::Other => {}
                }
            }
        })
        .ok()
}

fn stop_watchdog(
    done_flag: &AtomicBool,
    guard: &ProcessGuard,
    handle: Option<thread::JoinHandle<()>>,
) {
    done_flag.store(true, Ordering::SeqCst);
    guard.wake_watchdog();
    if let Some(h) = handle {
        let _ = h.join();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobWaitOutcome {
    MemoryLimitExceeded,
    Stopped,
    Timeout,
    Other,
}

fn reap_child(child: &mut Child, guard: &ProcessGuard) -> Option<std::process::ExitStatus> {
    if let Ok(Some(status)) = child.try_wait() {
        return Some(status);
    }
    // Give a cleanly finishing worker a brief moment to exit before forcing termination.
    let deadline = Instant::now() + Duration::from_millis(250);
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        thread::sleep(Duration::from_millis(5));
    }
    guard.terminate();
    let _ = child.kill();
    child.wait().ok()
}

// -----------------------------------------------------------------------------
// OS Process Isolation Guard (Windows Job Object + IOCP / fallback on non-Windows)
// -----------------------------------------------------------------------------

#[cfg(windows)]
const JOB_COMPLETION_KEY: usize = 0x434C_4E4A;
#[cfg(windows)]
const STOP_COMPLETION_KEY: usize = 0x434C_4E53;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateIoCompletionPort(
        file_handle: windows_sys::Win32::Foundation::HANDLE,
        existing_completion_port: windows_sys::Win32::Foundation::HANDLE,
        completion_key: usize,
        number_of_concurrent_threads: u32,
    ) -> windows_sys::Win32::Foundation::HANDLE;
    fn GetQueuedCompletionStatus(
        completion_port: windows_sys::Win32::Foundation::HANDLE,
        number_of_bytes_transferred: *mut u32,
        completion_key: *mut usize,
        overlapped: *mut *mut std::ffi::c_void,
        milliseconds: u32,
    ) -> i32;
    fn PostQueuedCompletionStatus(
        completion_port: windows_sys::Win32::Foundation::HANDLE,
        number_of_bytes_transferred: u32,
        completion_key: usize,
        overlapped: *const std::ffi::c_void,
    ) -> i32;
}

#[cfg(windows)]
struct ProcessGuard {
    job_handle: Mutex<usize>,
    iocp_handle: usize,
    oom_violated: AtomicBool,
}

#[cfg(windows)]
impl ProcessGuard {
    fn attach(child: &Child, max_process_memory_bytes: usize) -> Result<Self, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_JOB_MEMORY,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JobObjectAssociateCompletionPortInformation, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Anonymous Job Object creation with null security attributes & null name.
        let job: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!("CreateJobObjectW failed (win32 error {err})"));
        }

        // SAFETY: Zero-initialized POD Win32 struct.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        info.BasicLimitInformation.ActiveProcessLimit = 1;
        if max_process_memory_bytes > 0 {
            flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.ProcessMemoryLimit = max_process_memory_bytes;
            info.JobMemoryLimit = max_process_memory_bytes;
        }
        info.BasicLimitInformation.LimitFlags = flags;

        let ok_set = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok_set == 0 {
            let err = unsafe { GetLastError() };
            unsafe { CloseHandle(job) };
            return Err(format!("SetInformationJobObject failed (win32 error {err})"));
        }

        // Create an I/O completion port so the kernel notifies us immediately whenever
        // JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT / JOB_OBJECT_MSG_JOB_MEMORY_LIMIT fires.
        let iocp: HANDLE =
            unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
        if !iocp.is_null() {
            let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: JOB_COMPLETION_KEY as *mut std::ffi::c_void,
                CompletionPort: iocp,
            };
            let ok_assoc = unsafe {
                SetInformationJobObject(
                    job,
                    JobObjectAssociateCompletionPortInformation,
                    (&assoc as *const JOBOBJECT_ASSOCIATE_COMPLETION_PORT).cast(),
                    std::mem::size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
                )
            };
            if ok_assoc == 0 {
                let err = unsafe { GetLastError() };
                unsafe {
                    CloseHandle(iocp);
                    CloseHandle(job);
                }
                return Err(format!(
                    "SetInformationJobObject(AssociateCompletionPort) failed (win32 error {err})"
                ));
            }
        }

        let proc_handle = child.as_raw_handle() as HANDLE;
        let ok_assign = unsafe { AssignProcessToJobObject(job, proc_handle) };
        if ok_assign == 0 {
            let err = unsafe { GetLastError() };
            unsafe {
                if !iocp.is_null() {
                    CloseHandle(iocp);
                }
                CloseHandle(job);
            }
            return Err(format!("AssignProcessToJobObject failed (win32 error {err})"));
        }

        Ok(Self {
            job_handle: Mutex::new(job as usize),
            iocp_handle: iocp as usize,
            oom_violated: AtomicBool::new(false),
        })
    }

    fn wait_for_job_event(&self, timeout: Duration) -> JobWaitOutcome {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::SystemServices::{
            JOB_OBJECT_MSG_JOB_MEMORY_LIMIT, JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT,
        };
        if self.iocp_handle == 0 {
            thread::sleep(timeout);
            return JobWaitOutcome::Timeout;
        }
        let mut msg_id = 0u32;
        let mut key = 0usize;
        let mut overlapped: *mut std::ffi::c_void = std::ptr::null_mut();
        let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
        // SAFETY: `iocp_handle` remains open until `Drop`, which cannot run while `Arc<Self>` is alive.
        let ok = unsafe {
            GetQueuedCompletionStatus(
                self.iocp_handle as HANDLE,
                &mut msg_id,
                &mut key,
                &mut overlapped,
                ms,
            )
        };
        if ok == 0 {
            return JobWaitOutcome::Timeout;
        }
        if key == STOP_COMPLETION_KEY {
            return JobWaitOutcome::Stopped;
        }
        if key == JOB_COMPLETION_KEY
            && matches!(
                msg_id,
                JOB_OBJECT_MSG_PROCESS_MEMORY_LIMIT | JOB_OBJECT_MSG_JOB_MEMORY_LIMIT
            )
        {
            self.oom_violated.store(true, Ordering::SeqCst);
            return JobWaitOutcome::MemoryLimitExceeded;
        }
        JobWaitOutcome::Other
    }

    fn drain_oom_events(&self) {
        if self.iocp_handle == 0 {
            return;
        }
        for _ in 0..64 {
            match self.wait_for_job_event(Duration::ZERO) {
                JobWaitOutcome::Timeout => break,
                JobWaitOutcome::MemoryLimitExceeded => break,
                JobWaitOutcome::Stopped | JobWaitOutcome::Other => continue,
            }
        }
    }

    fn wake_watchdog(&self) {
        use windows_sys::Win32::Foundation::HANDLE;
        if self.iocp_handle != 0 {
            // SAFETY: Posts a sentinel packet to wake `GetQueuedCompletionStatus` immediately.
            unsafe {
                let _ = PostQueuedCompletionStatus(
                    self.iocp_handle as HANDLE,
                    0,
                    STOP_COMPLETION_KEY,
                    std::ptr::null(),
                );
            }
        }
    }

    fn is_oom_violated(&self) -> bool {
        self.oom_violated.load(Ordering::SeqCst)
    }

    fn terminate(&self) {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        let guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != 0 {
            // SAFETY: Valid Job Object handle owned by this ProcessGuard under mutex lock.
            unsafe {
                let _ = TerminateJobObject(*guard as HANDLE, 1);
            }
        }
    }

    fn peak_memory_bytes(&self) -> Option<usize> {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::{
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            QueryInformationJobObject,
        };
        let guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == 0 {
            return None;
        }
        // SAFETY: Zero-initialized Win32 POD struct queried from valid Job Object handle.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            QueryInformationJobObject(
                *guard as HANDLE,
                JobObjectExtendedLimitInformation,
                (&mut info as *mut JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            None
        } else {
            Some(info.PeakProcessMemoryUsed.max(info.PeakJobMemoryUsed))
        }
    }
}

#[cfg(windows)]
impl Drop for ProcessGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        let mut guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        let raw_job = *guard;
        *guard = 0;
        drop(guard);
        if raw_job != 0 {
            // SAFETY: Closes owned Job Object handle (kills any remaining process via KILL_ON_JOB_CLOSE).
            unsafe {
                let _ = CloseHandle(raw_job as HANDLE);
            }
        }
        if self.iocp_handle != 0 {
            let raw_iocp = self.iocp_handle;
            self.iocp_handle = 0;
            // SAFETY: Watchdog has already been joined before `Arc<ProcessGuard>` drops.
            unsafe {
                let _ = CloseHandle(raw_iocp as HANDLE);
            }
        }
    }
}

#[cfg(not(windows))]
struct ProcessGuard {
    pid: u32,
}

#[cfg(not(windows))]
impl ProcessGuard {
    fn attach(child: &Child, _max_process_memory_bytes: usize) -> Result<Self, String> {
        Ok(Self { pid: child.id() })
    }

    fn wait_for_job_event(&self, timeout: Duration) -> JobWaitOutcome {
        thread::sleep(timeout);
        JobWaitOutcome::Timeout
    }

    fn drain_oom_events(&self) {}

    fn wake_watchdog(&self) {}

    fn is_oom_violated(&self) -> bool {
        false
    }

    fn terminate(&self) {
        let _ = self.pid;
    }

    fn peak_memory_bytes(&self) -> Option<usize> {
        None
    }
}

// -----------------------------------------------------------------------------
// In-memory byte pipe used by `run_sandbox_in_process`
// -----------------------------------------------------------------------------

#[allow(dead_code)]
struct MemoryPipeInner {
    buf: VecDeque<u8>,
    writer_closed: bool,
    reader_closed: bool,
}

#[allow(dead_code)]
struct MemoryPipeWriter(Arc<(Mutex<MemoryPipeInner>, Condvar)>);
#[allow(dead_code)]
struct MemoryPipeReader(Arc<(Mutex<MemoryPipeInner>, Condvar)>);

#[allow(dead_code)]
fn memory_pipe() -> (MemoryPipeWriter, MemoryPipeReader) {
    let shared = Arc::new((
        Mutex::new(MemoryPipeInner {
            buf: VecDeque::new(),
            writer_closed: false,
            reader_closed: false,
        }),
        Condvar::new(),
    ));
    (MemoryPipeWriter(Arc::clone(&shared)), MemoryPipeReader(shared))
}

impl Write for MemoryPipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let (lock, cvar) = &*self.0;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        if inner.reader_closed {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "pipe reader closed"));
        }
        inner.buf.extend(data);
        cvar.notify_all();
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for MemoryPipeWriter {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        inner.writer_closed = true;
        cvar.notify_all();
    }
}

impl Read for MemoryPipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let (lock, cvar) = &*self.0;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        while inner.buf.is_empty() && !inner.writer_closed {
            inner = cvar.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
        if inner.buf.is_empty() {
            return Ok(0);
        }
        let n = out.len().min(inner.buf.len());
        for slot in &mut out[..n] {
            *slot = inner.buf.pop_front().unwrap_or(0);
        }
        Ok(n)
    }
}

impl Drop for MemoryPipeReader {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.0;
        let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
        inner.reader_closed = true;
        cvar.notify_all();
    }
}

// -----------------------------------------------------------------------------
// Built-in subprocess test trampoline for `cargo test --bin app`
// -----------------------------------------------------------------------------

#[cfg(test)]
#[test]
#[ignore]
fn sandbox_worker_test_trampoline() {
    // Only enter worker stdio loop when explicitly spawned by `run_sandbox_subprocess`.
    if std::env::var_os(TEST_WORKER_ENV).is_none() {
        return;
    }
    let _ = io::stdout().write_all(b"\n");
    let _ = io::stdout().flush();
    let code = run_worker_stdio();
    std::process::exit(code);
}

#[cfg(test)]
mod core_tests {
    use super::*;
    use crate::test_env::TestEnv;
    use serde_json::json;

    struct EchoHost {
        calls: usize,
    }

    impl SandboxHost for EchoHost {
        fn exported_functions(&self) -> Vec<String> {
            vec!["echo_add".into()]
        }

        fn handle_call(&mut self, req: HostRequest) -> HostResponse {
            self.calls += 1;
            match req.name.as_str() {
                "echo_add" => {
                    let a = req.arg_i64(0, "a").unwrap_or(0);
                    let b = req.arg_i64(1, "b").unwrap_or(0);
                    HostResponse::ok(json!({ "sum": a + b }))
                }
                other => HostResponse::err(HostExcType::NameError, format!("unknown: {other}")),
            }
        }
    }

    #[test]
    fn core_subprocess_runs_in_separate_pid_with_host_ipc_and_ro_mount() {
        let env = TestEnv::new("sbx_core_subproc");
        let dir = env.path("data");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "cellan-ok").unwrap();

        let mut cfg = SandboxConfig::new(
            r#"
from pathlib import Path
text = Path("/input/hello.txt").read_text()
res = echo_add(19, b=23)
print("hi", text, res["sum"])
{"text": text, "sum": res["sum"]}
"#,
        );
        cfg.input_mounts = mount_specs_from_paths(&[dir]);
        let mut host = EchoHost { calls: 0 };
        let cancel = SandboxCancel::new();

        let out = run_sandbox_subprocess(&cfg, &mut host, &cancel).expect("subprocess should succeed");
        assert_eq!(host.calls, 1);
        assert_eq!(out.value, json!({ "text": "cellan-ok", "sum": 42 }));
        assert!(out.stdout.contains("hi cellan-ok 42"));
        assert!(out.stats.worker_pid.is_some());
        assert_ne!(out.stats.worker_pid, Some(std::process::id()));
    }

    #[test]
    fn core_subprocess_job_object_kills_only_worker_on_small_step_oom() {
        let _env = TestEnv::new("sbx_core_oom");
        let mut cfg = SandboxConfig::new(
            r#"
try:
    a = []
    while True:
        a.append("x" * 65536)
except BaseException:
    pass
"#,
        );
        cfg.limits.max_process_memory_bytes = 96 * 1024 * 1024;
        cfg.limits.max_memory_bytes = 96 * 1024 * 1024;
        cfg.limits.max_feed_duration_ms = 10_000;
        cfg.limits.wall_timeout_ms = 15_000;

        let mut host = EchoHost { calls: 0 };
        let cancel = SandboxCancel::new();
        let err = run_sandbox_subprocess(&cfg, &mut host, &cancel)
            .expect_err("small-step OOM must kill worker cleanly");
        assert!(
            matches!(err, SandboxError::MemoryLimitExceeded { .. }),
            "expected MemoryLimitExceeded, got: {err:?}"
        );
    }

    #[test]
    fn core_subprocess_cancel_kills_worker_promptly() {
        let _env = TestEnv::new("sbx_core_cancel");
        let mut cfg = SandboxConfig::new("while True:\n    pass\n");
        cfg.limits.max_feed_duration_ms = 15_000;
        cfg.limits.wall_timeout_ms = 20_000;

        let cancel = SandboxCancel::new();
        let cancel_bg = cancel.clone();
        let trigger = thread::spawn(move || {
            thread::sleep(Duration::from_millis(120));
            cancel_bg.cancel();
        });

        let t0 = Instant::now();
        let mut host = EchoHost { calls: 0 };
        let err = run_sandbox_subprocess(&cfg, &mut host, &cancel)
            .expect_err("cancelled run must return Cancelled");
        trigger.join().unwrap();

        assert!(
            matches!(err, SandboxError::Cancelled),
            "expected Cancelled, got: {err:?}"
        );
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "cancellation took too long: {:?}",
            t0.elapsed()
        );
    }

    #[test]
    fn core_in_process_runner_round_trip() {
        let _env = TestEnv::new("sbx_core_inproc");
        let cfg = SandboxConfig::new("echo_add(7, 8)['sum']");
        let mut host = EchoHost { calls: 0 };
        let cancel = SandboxCancel::new();
        let out = run_sandbox_in_process(&cfg, &mut host, &cancel).unwrap();
        assert_eq!(out.value, json!(15));
        assert_eq!(host.calls, 1);
    }

    #[test]
    fn core_create_only_output_dir_blocks_overwrites_and_escapes() {
        let env = TestEnv::new("sbx_core_outdir");
        let out_root = env.path("out");
        std::fs::create_dir_all(&out_root).unwrap();
        std::fs::write(out_root.join("existing.xlsx"), b"ORIGINAL").unwrap();

        let mut guard = CreateOnlyOutputDir::new(OutputDirSpec::new(out_root.clone())).unwrap();

        let created = guard
            .write_new_file("sub/new_report.xlsx", b"PK\x03\x04demo")
            .unwrap();
        assert_eq!(created.virtual_path, "/output/sub/new_report.xlsx");
        assert_eq!(created.bytes_written, 8);
        assert!(out_root.join("sub").join("new_report.xlsx").exists());

        // Overwrite existing file -> FileExistsError, original untouched.
        let err = guard.write_new_file("existing.xlsx", b"OVERWRITE").unwrap_err();
        assert_eq!(err.exc_type, HostExcType::FileExistsError);
        assert_eq!(std::fs::read(out_root.join("existing.xlsx")).unwrap(), b"ORIGINAL");

        // Re-creating the newly created file -> FileExistsError.
        let err = guard.write_new_file("/output/sub/new_report.xlsx", b"DUP").unwrap_err();
        assert_eq!(err.exc_type, HostExcType::FileExistsError);

        // Traversal, drive prefix, ADS, null byte, disallowed ext, reserved device name.
        for bad in [
            "../escape.xlsx",
            "/output/../escape.xlsx",
            "sub/../../escape.csv",
            "C:/Windows/evil.txt",
            "evil.xlsx:ads",
            "evil\0.xlsx",
            "script.exe",
            "CON.txt",
            "NUL.xlsx",
            "foo.xlsx.",
        ] {
            let err = guard.write_new_file(bad, b"x").unwrap_err();
            assert!(
                !err.message.contains(&out_root.to_string_lossy().to_string()),
                "error leaked host path for `{bad}`: {}",
                err.message
            );
        }
    }

    #[test]
    fn core_protocol_defaults_progress_and_serde_compat() {
        assert!(
            DEFAULT_HOST_FUNCTIONS.contains(&"export_filtered_xlsx"),
            "DEFAULT_HOST_FUNCTIONS must register export_filtered_xlsx"
        );

        let limits = SandboxLimits::default();
        assert_eq!(limits.wall_timeout_ms, 120_000);
        assert_eq!(limits.idle_timeout_ms, DEFAULT_IDLE_TIMEOUT_MS);
        assert_eq!(limits.idle_timeout_ms, 20_000);
        assert_eq!(limits.max_feed_duration_ms, 20_000);
        assert_eq!(limits.max_suspensions, 10_000);

        // Serde backward compatibility: legacy payload without `idle_timeout_ms` defaults cleanly.
        let legacy_json = r#"{
            "max_feed_duration_ms": 15000,
            "wall_timeout_ms": 60000,
            "max_memory_bytes": 67108864,
            "max_process_memory_bytes": 201326592,
            "max_recursion_depth": 256,
            "max_suspensions": 5000,
            "max_stdout_bytes": 65536
        }"#;
        let parsed: SandboxLimits = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(parsed.idle_timeout_ms, DEFAULT_IDLE_TIMEOUT_MS);
        assert_eq!(parsed.wall_timeout_ms, 60_000);

        // Lock-free SandboxProgress counters and monotonic activity heartbeat.
        let progress = SandboxProgress::new();
        progress.add_cells(12);
        progress.add_cells(8);
        progress.inc_images();
        progress.inc_images();
        progress.inc_exported();
        progress.inc_host_calls();
        progress.touch_activity();
        let snap = progress.snapshot();
        assert_eq!(snap.cells_written, 20);
        assert_eq!(snap.images_inserted, 2);
        assert_eq!(snap.files_exported, 1);
        assert_eq!(snap.host_calls, 1);
    }

    #[test]
    fn core_subprocess_idle_timeout_kills_hung_worker() {
        let _env = TestEnv::new("sbx_core_idle_timeout");
        // Complete one host call so subprocess startup is finished before measuring idle spin.
        let mut cfg = SandboxConfig::new("echo_add(1, 2)\nwhile True:\n    pass\n");
        cfg.limits.idle_timeout_ms = 400;
        cfg.limits.wall_timeout_ms = 10_000;
        cfg.limits.max_feed_duration_ms = 10_000;

        let progress = Arc::new(SandboxProgress::new());
        cfg.progress = Some(Arc::clone(&progress));

        let t0 = Instant::now();
        let mut host = EchoHost { calls: 0 };
        let err = run_sandbox_subprocess(&cfg, &mut host, &SandboxCancel::new())
            .expect_err("hung worker must be killed by idle_timeout_ms");
        let elapsed = t0.elapsed();

        assert_eq!(host.calls, 1);
        assert_eq!(progress.snapshot().host_calls, 1);
        assert!(
            matches!(
                err,
                SandboxError::Timeout {
                    kind: TimeoutKind::Idle,
                    ..
                }
            ),
            "expected TimeoutKind::Idle, got: {err:?}"
        );
        assert!(
            err.to_string().contains("idle timeout"),
            "Display should distinguish idle timeout: {err}"
        );
        assert!(
            err.user_message().contains("空闲超时"),
            "user_message should distinguish idle timeout: {}",
            err.user_message()
        );
        assert!(
            elapsed < Duration::from_secs(5),
            "idle timeout took too long (expected well below 10s wall cap): {elapsed:?}"
        );
    }

    struct SlowProgressHost {
        progress: Arc<SandboxProgress>,
        sleep_per_call: Duration,
        heartbeat_chunks: usize,
    }

    impl SandboxHost for SlowProgressHost {
        fn exported_functions(&self) -> Vec<String> {
            vec!["slow_step".into(), "heartbeat_op".into()]
        }

        fn handle_call(&mut self, req: HostRequest) -> HostResponse {
            match req.name.as_str() {
                "slow_step" => {
                    let i = req.arg_i64(0, "i").unwrap_or(0);
                    thread::sleep(self.sleep_per_call);
                    self.progress.add_cells(10);
                    HostResponse::ok(json!({ "i": i }))
                }
                "heartbeat_op" => {
                    for _ in 0..self.heartbeat_chunks {
                        thread::sleep(self.sleep_per_call);
                        self.progress.inc_images();
                    }
                    HostResponse::ok(json!({ "chunks": self.heartbeat_chunks }))
                }
                other => HostResponse::err(HostExcType::NameError, format!("unknown: {other}")),
            }
        }
    }

    #[test]
    fn core_subprocess_active_host_calls_survive_past_idle_timeout() {
        let _env = TestEnv::new("sbx_core_idle_alive");
        let progress = Arc::new(SandboxProgress::new());
        let mut cfg = SandboxConfig::new(
            r#"
total = 0
for i in range(6):
    total += slow_step(i)["i"]
total
"#,
        );
        cfg.limits.idle_timeout_ms = 350;
        cfg.limits.wall_timeout_ms = 10_000;
        cfg.limits.max_feed_duration_ms = 10_000;
        cfg.progress = Some(Arc::clone(&progress));

        let mut host = SlowProgressHost {
            progress: Arc::clone(&progress),
            sleep_per_call: Duration::from_millis(120),
            heartbeat_chunks: 0,
        };
        let t0 = Instant::now();
        let out = run_sandbox_subprocess(&cfg, &mut host, &SandboxCancel::new())
            .expect("active host calls must keep refreshing idle deadline");

        assert!(
            t0.elapsed() > Duration::from_millis(500),
            "expected total duration to exceed idle_timeout_ms (350ms), elapsed={:?}",
            t0.elapsed()
        );
        assert_eq!(out.value, json!(15));
        let snap = progress.snapshot();
        assert_eq!(snap.host_calls, 6);
        assert_eq!(snap.cells_written, 60);
    }

    #[test]
    fn core_subprocess_slow_host_op_with_heartbeat_survives_idle_timeout() {
        let _env = TestEnv::new("sbx_core_host_heartbeat");
        let progress = Arc::new(SandboxProgress::new());
        let mut cfg = SandboxConfig::new(r#"heartbeat_op()["chunks"]"#);
        cfg.limits.idle_timeout_ms = 350;
        cfg.limits.wall_timeout_ms = 10_000;
        cfg.limits.max_feed_duration_ms = 10_000;
        cfg.progress = Some(Arc::clone(&progress));

        let mut host = SlowProgressHost {
            progress: Arc::clone(&progress),
            sleep_per_call: Duration::from_millis(100),
            heartbeat_chunks: 6,
        };
        let t0 = Instant::now();
        let out = run_sandbox_subprocess(&cfg, &mut host, &SandboxCancel::new())
            .expect("slow host op calling progress.touch_activity()/inc_images() must survive");

        assert!(
            t0.elapsed() > Duration::from_millis(450),
            "expected total duration to exceed idle_timeout_ms (350ms), elapsed={:?}",
            t0.elapsed()
        );
        assert_eq!(out.value, json!(6));
        let snap = progress.snapshot();
        assert_eq!(snap.host_calls, 1);
        assert_eq!(snap.images_inserted, 6);
    }

    #[test]
    fn core_subprocess_wall_timeout_enforced_despite_active_host_calls() {
        let _env = TestEnv::new("sbx_core_wall_timeout");
        let progress = Arc::new(SandboxProgress::new());
        let mut cfg = SandboxConfig::new("while True:\n    slow_step(1)\n");
        cfg.limits.idle_timeout_ms = 5_000;
        cfg.limits.wall_timeout_ms = 500;
        cfg.limits.max_feed_duration_ms = 5_000;
        cfg.progress = Some(Arc::clone(&progress));

        let mut host = SlowProgressHost {
            progress: Arc::clone(&progress),
            sleep_per_call: Duration::from_millis(40),
            heartbeat_chunks: 0,
        };
        let err = run_sandbox_subprocess(&cfg, &mut host, &SandboxCancel::new())
            .expect_err("wall_timeout_ms must fire even when host calls stay active");

        assert!(
            matches!(
                err,
                SandboxError::Timeout {
                    kind: TimeoutKind::Wall,
                    ..
                }
            ),
            "expected TimeoutKind::Wall, got: {err:?}"
        );
        assert!(
            err.to_string().contains("wall-clock"),
            "Display should distinguish wall-clock timeout: {err}"
        );
        assert!(
            err.user_message().contains("总时长上限"),
            "user_message should distinguish wall-clock timeout: {}",
            err.user_message()
        );
    }

    struct DefaultExportCheckHost;

    impl SandboxHost for DefaultExportCheckHost {
        fn handle_call(&mut self, req: HostRequest) -> HostResponse {
            if req.name == "export_filtered_xlsx" {
                HostResponse::ok(json!({
                    "path": req.arg_str(0, "rel_path").unwrap_or(""),
                    "rows": req.param(1, "row_indices").and_then(|v| v.as_array()).map_or(0, Vec::len),
                    "header_rows": req.arg_i64(3, "header_rows").unwrap_or(1),
                }))
            } else {
                HostResponse::err(HostExcType::NameError, format!("unexpected op: {}", req.name))
            }
        }
    }

    #[test]
    fn core_subprocess_exposes_export_filtered_xlsx_by_default() {
        let _env = TestEnv::new("sbx_core_export_filtered_fn");
        let cfg = SandboxConfig::new(
            r#"export_filtered_xlsx("/output/sales.xlsx", [2, 4, 5], header_rows=2)"#,
        );
        let mut host = DefaultExportCheckHost;
        let out = run_sandbox_subprocess(&cfg, &mut host, &SandboxCancel::new())
            .expect("export_filtered_xlsx should be registered in DEFAULT_HOST_FUNCTIONS");
        assert_eq!(
            out.value,
            json!({
                "path": "/output/sales.xlsx",
                "rows": 3,
                "header_rows": 2,
            })
        );
    }
}
