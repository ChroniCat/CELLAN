//! Subprocess-isolated Python sandbox for CELLAN's built-in AI assistant.
//!
//! Spawns `CELLAN.exe --sandbox-worker` (with `CREATE_NO_WINDOW` and a Windows
//! Job Object enforcing `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` +
//! `JOB_OBJECT_LIMIT_PROCESS_MEMORY` + `ActiveProcessLimit = 1`), communicates
//! over bounded framed JSON-lines stdio pipes, services ALL `OsCall` and
//! `HostCall` requests on the parent host (zero host paths or `std::fs` inside
//! the worker), supports warm persistent `MontyRepl` sessions (`SandboxSession`),
//! and guarantees instant cancellation and wall/idle deadline enforcement with
//! zero orphan processes.

mod filtered_formulas;
pub mod fs_guard;
pub mod host_ops;
pub mod io_helpers;
pub mod protocol;
pub(crate) mod runtime;
pub(crate) mod preflight;
pub mod worker;

#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::fmt;
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use monty_fs::MountCallOutcome;
use monty_types::{
    DateTimeSource, ExcType, ExtFunctionResult, IMPORT_CALL, IMPORT_STUBS_CALL, MontyDate,
    MontyDateTime, MontyException, MontyObject, OsFunctionCall, local_wall_clock,
};
use serde_json::Value as JsonValue;

#[allow(unused_imports)]
pub use fs_guard::{
    ALLOWED_OUTPUT_EXTS, CreateOnlyOutputDir, CreatedOutputFile, GuardError, OutputDirSpec,
    ReadOnlyMounts, VirtualFileEntry, mount_specs_from_paths, virtual_path_for_mount,
};
#[allow(unused_imports)]
pub use protocol::{
    DEFAULT_HOST_FUNCTIONS, DEFAULT_IDLE_TIMEOUT_MS, DEFAULT_TURN_TIMEOUT_MS, ExecRequest,
    HostExcType, HostRequest, HostResponse, MountSpec, OsWireResult, SANDBOX_WORKER_FLAG,
    SandboxLimits, SandboxProgress, SandboxProgressSnapshot, SandboxStats,
};
pub use worker::run_worker_stdio;

use protocol::{
    CHECKPOINT_IPC_RAW_CHUNK_BYTES, ParentMsg, RangeCellValue, RangeData, StartRequest, WorkerMsg,
    read_frame, write_frame,
};

const MAX_CODE_BYTES: usize = 2 * 1024 * 1024;
const MAX_STDERR_CAPTURE_BYTES: usize = 16 * 1024;
const WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(20);
const STARTUP_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
/// Per-session parent RAM cap for offloaded Python checkpoints (96 MiB) (F42).
const MAX_SESSION_CHECKPOINT_BYTES: usize = 96 * 1024 * 1024;
/// Global host-process RAM cap across all live warm sandbox checkpoints (128 MiB) (F42).
const MAX_GLOBAL_PARENT_CHECKPOINT_BYTES: usize = 128 * 1024 * 1024;

static GLOBAL_PARENT_CHECKPOINT_BYTES: AtomicUsize = AtomicUsize::new(0);

/// Parent-side checkpoint byte store with explicit per-session and global RAII
/// memory accounting (F42). Moves CBOR checkpoint blobs out of the child's
/// 192 MiB Windows Job Object without ever writing workbook data to `%TEMP%`.
struct ParentCheckpointVault {
    bytes: Option<Vec<u8>>,
    accounted_bytes: usize,
    max_session_bytes: usize,
    max_global_bytes: usize,
}

impl Default for ParentCheckpointVault {
    fn default() -> Self {
        Self::with_limits(
            MAX_SESSION_CHECKPOINT_BYTES,
            MAX_GLOBAL_PARENT_CHECKPOINT_BYTES,
        )
    }
}

impl ParentCheckpointVault {
    fn with_limits(max_session_bytes: usize, max_global_bytes: usize) -> Self {
        Self {
            bytes: None,
            accounted_bytes: 0,
            max_session_bytes,
            max_global_bytes,
        }
    }

    #[cfg(test)]
    fn accounted_bytes(&self) -> usize {
        self.accounted_bytes
    }

    fn bytes(&self) -> Option<&[u8]> {
        self.bytes.as_deref()
    }

    fn clear(&mut self) {
        self.bytes = None;
        let prev = std::mem::take(&mut self.accounted_bytes);
        if prev > 0 {
            GLOBAL_PARENT_CHECKPOINT_BYTES.fetch_sub(prev, Ordering::AcqRel);
        }
    }

    #[cfg(test)]
    fn try_replace(&mut self, next: Vec<u8>) -> bool {
        if !self.reserve(next.len()) {
            return false;
        }
        self.bytes = Some(next);
        true
    }

    fn reserve(&mut self, len: usize) -> bool {
        if len > self.max_session_bytes {
            return false;
        }
        // Release the session's previous blob first so replacing a large dump
        // never needs 2x global headroom.
        self.clear();
        if len > 0 {
            let mut cur = GLOBAL_PARENT_CHECKPOINT_BYTES.load(Ordering::Acquire);
            loop {
                let Some(updated) = cur.checked_add(len) else {
                    return false;
                };
                if updated > self.max_global_bytes {
                    return false;
                }
                match GLOBAL_PARENT_CHECKPOINT_BYTES.compare_exchange_weak(
                    cur,
                    updated,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(observed) => cur = observed,
                }
            }
        }
        self.accounted_bytes = len;
        true
    }
}

impl Drop for ParentCheckpointVault {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
fn global_parent_checkpoint_bytes() -> usize {
    GLOBAL_PARENT_CHECKPOINT_BYTES.load(Ordering::Acquire)
}

struct IncomingCheckpoint {
    buf: Vec<u8>,
    reservation: ParentCheckpointVault,
    expected_total: usize,
    expected_seq: u32,
    rejected: bool,
}

impl IncomingCheckpoint {
    fn begin(total_bytes: usize, vault: &ParentCheckpointVault) -> Self {
        let mut reservation =
            ParentCheckpointVault::with_limits(vault.max_session_bytes, vault.max_global_bytes);
        let mut buf = Vec::new();
        // A partial upload and an accepted checkpoint share the same cap.
        // Reserve first. Dropping this object unwinds both cancellation and
        // any framing error without displacing another session's state.
        let rejected =
            !reservation.reserve(total_bytes) || buf.try_reserve_exact(total_bytes).is_err();
        if rejected {
            reservation.clear();
        }
        Self {
            buf,
            reservation,
            expected_total: total_bytes,
            expected_seq: 0,
            rejected,
        }
    }

    fn finish(mut self, vault: &mut ParentCheckpointVault) -> bool {
        if self.rejected || self.buf.len() != self.expected_total {
            return false;
        }
        self.reservation.bytes = Some(self.buf);
        *vault = self.reservation;
        true
    }
}

fn stream_checkpoint_to_worker<W: Write>(writer: &mut W, bytes: &[u8]) -> io::Result<()> {
    let total_bytes = bytes.len();
    if total_bytes == 0 {
        return write_frame(
            writer,
            &ParentMsg::CheckpointLoadChunk {
                seq: 0,
                total_bytes: 0,
                data_hex: String::new(),
                is_last: true,
            },
        );
    }
    let chunks = bytes.chunks(CHECKPOINT_IPC_RAW_CHUNK_BYTES);
    let chunk_count = chunks.len();
    for (idx, chunk) in chunks.enumerate() {
        write_frame(
            writer,
            &ParentMsg::CheckpointLoadChunk {
                seq: idx as u32,
                total_bytes,
                data_hex: hex::encode(chunk),
                is_last: idx + 1 == chunk_count,
            },
        )?;
    }
    Ok(())
}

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
    /// Single Python compute turn timeout (`max_turn_duration_ms`, between two host/OS calls) exceeded.
    Turn,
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
                TimeoutKind::Turn => format!(
                    "Python 沙箱单轮连续计算超时（已耗时 {elapsed_ms} ms），子进程已安全终止。"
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
                TimeoutKind::Turn => write!(
                    f,
                    "TimeoutError: Python single-turn compute time limit exceeded ({elapsed_ms} ms)"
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

/// Measure only the parent callback, excluding the worker's IPC round trip.
/// Keep sub-millisecond calls in the sum until the final conversion.
#[derive(Default)]
struct HostTiming(Duration);

impl HostTiming {
    fn call(&mut self, host: &mut dyn SandboxHost, op: HostRequest) -> HostResponse {
        let started = Instant::now();
        let reply = host.handle_call(op);
        self.0 += started.elapsed();
        reply
    }
}

fn with_host_timing(
    config: &SandboxConfig,
    run: impl FnOnce(&mut HostTiming) -> Result<SandboxResult, SandboxError>,
) -> Result<SandboxResult, SandboxError> {
    if let Some(progress) = &config.progress {
        progress.set_host_elapsed_ms(0);
    }
    let started = Instant::now();
    let mut timing = HostTiming::default();
    let mut outcome = run(&mut timing);
    let host_ms = timing.0.as_millis() as u64;
    if let Some(progress) = &config.progress {
        progress.set_host_elapsed_ms(host_ms);
    }
    match &mut outcome {
        Ok(SandboxResult { stats, .. })
        | Err(SandboxError::MemoryLimitExceeded { stats, .. })
        | Err(SandboxError::ScriptError { stats, .. })
        | Err(SandboxError::WorkerFailed { stats, .. }) => {
            // Some IPC failures have no worker telemetry.
            if stats.elapsed_ms == 0 && host_ms > 0 {
                stats.elapsed_ms = started.elapsed().as_millis() as u64;
            }
            stats.host_elapsed_ms = host_ms;
        }
        Err(
            SandboxError::Cancelled | SandboxError::Timeout { .. } | SandboxError::InvalidConfig(_),
        ) => {}
    }
    outcome
}

/// Persistent warm `--sandbox-worker` subprocess backed by `MontyRepl`.
///
/// Variables, functions, and imports persist across successful `exec()` calls.
/// Rejected or failed snippets roll back before reuse. ALL `OsCall` operations stay
/// strictly inside the parent process via `ReadOnlyMounts`. Dropping the session
/// sends `Shutdown` and closes the Windows Job Object with zero orphan processes.
pub struct SandboxSession {
    input_mounts: Vec<MountSpec>,
    mounts: ReadOnlyMounts,
    max_process_memory_bytes: usize,
    worker_pid: u32,
    process: SessionProcess,
    checkpoint_vault: ParentCheckpointVault,
    rollback_pending: bool,
    background_cleanup: bool,
}

/// Own all blocking shutdown operations together so the UI can hand them off.
#[derive(Default)]
struct SessionProcess {
    child: Option<Child>,
    guard: Option<Arc<ProcessGuard>>,
    child_stdin: Option<ChildStdin>,
    child_stdout: Option<BufReader<ChildStdout>>,
    stderr_handle: Option<thread::JoinHandle<String>>,
}

#[allow(dead_code)]
impl SandboxSession {
    /// Spawns a warm persistent sandbox worker using the default executable/arguments.
    pub fn spawn(
        input_mounts: Vec<MountSpec>,
        max_process_memory_bytes: usize,
    ) -> Result<Self, SandboxError> {
        Self::spawn_with_worker(input_mounts, max_process_memory_bytes, None, Vec::new())
    }

    /// Spawns a warm persistent sandbox worker with optional worker executable/arguments override.
    pub fn spawn_with_worker(
        input_mounts: Vec<MountSpec>,
        max_process_memory_bytes: usize,
        worker_exe: Option<PathBuf>,
        worker_args: Vec<String>,
    ) -> Result<Self, SandboxError> {
        Self::spawn_internal(
            input_mounts,
            max_process_memory_bytes,
            worker_exe.as_deref(),
            &worker_args,
            None,
        )
    }

    fn spawn_internal(
        input_mounts: Vec<MountSpec>,
        max_process_memory_bytes: usize,
        worker_exe: Option<&Path>,
        worker_args: &[String],
        cancel: Option<&SandboxCancel>,
    ) -> Result<Self, SandboxError> {
        if cancel.is_some_and(SandboxCancel::is_cancelled) {
            return Err(SandboxError::Cancelled);
        }

        // Initialize and confine mounts strictly on the parent host; worker NEVER receives host paths.
        let mounts = ReadOnlyMounts::from_specs(&input_mounts)
            .map_err(|err| SandboxError::InvalidConfig(err.to_string()))?;

        let (exe_path, resolved_args, is_test_trampoline) =
            resolve_worker_command_parts(worker_exe, worker_args)?;

        let mut cmd = Command::new(&exe_path);
        cmd.args(&resolved_args)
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

        let mut child = cmd.spawn().map_err(|e| SandboxError::WorkerFailed {
            message: format!("failed to spawn sandbox worker: {e}"),
            stdout: String::new(),
            stats: SandboxStats::default(),
        })?;
        let child_pid = child.id();

        let guard = match ProcessGuard::attach(&child, max_process_memory_bytes) {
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

        let mut child_stdin = match child.stdin.take() {
            Some(stdin) => stdin,
            None => {
                guard.terminate();
                let _ = child.kill();
                let _ = child.wait();
                return Err(SandboxError::WorkerFailed {
                    message: "sandbox worker stdin pipe missing".into(),
                    stdout: String::new(),
                    stats: SandboxStats {
                        worker_pid: Some(child_pid),
                        ..SandboxStats::default()
                    },
                });
            }
        };
        let child_stdout = match child.stdout.take() {
            Some(stdout) => stdout,
            None => {
                drop(child_stdin);
                guard.terminate();
                let _ = child.kill();
                let _ = child.wait();
                return Err(SandboxError::WorkerFailed {
                    message: "sandbox worker stdout pipe missing".into(),
                    stdout: String::new(),
                    stats: SandboxStats {
                        worker_pid: Some(child_pid),
                        ..SandboxStats::default()
                    },
                });
            }
        };
        let child_stderr = child.stderr.take();

        // Drain stderr concurrently (bounded capture) so child can never block on stderr writes.
        let stderr_handle = thread::Builder::new()
            .name("ai-sandbox-stderr".into())
            .spawn(move || capture_bounded_stderr(child_stderr))
            .ok();

        let mut reader = BufReader::new(child_stdout);
        let started = Instant::now();
        let done_flag = Arc::new(AtomicBool::new(false));
        let kill_reason = Arc::new(AtomicU8::new(KILL_NONE));
        let startup_progress = Arc::new(SandboxProgress::new());
        let startup_cancel = cancel.cloned().unwrap_or_default();
        let watchdog_handle = match spawn_watchdog(
            Arc::clone(&guard),
            startup_cancel.clone(),
            started,
            STARTUP_HANDSHAKE_TIMEOUT,
            None,
            startup_progress,
            Arc::clone(&done_flag),
            Arc::clone(&kill_reason),
        ) {
            Ok(handle) => handle,
            Err(err) => {
                drop(child_stdin);
                drop(reader);
                guard.terminate();
                let peak_mem = guard.peak_memory_bytes();
                let _ = reap_child_immediate(&mut child, &guard);
                let _ = stderr_handle.and_then(|h| h.join().ok());
                drop(guard);
                return Err(SandboxError::WorkerFailed {
                    message: format!("failed to start sandbox startup watchdog thread: {err}"),
                    stdout: String::new(),
                    stats: SandboxStats {
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        worker_pid: Some(child_pid),
                        peak_process_memory_bytes: peak_mem,
                        ..SandboxStats::default()
                    },
                });
            }
        };

        let handshake: Result<u32, io::Error> = (|| {
            write_frame(&mut child_stdin, &ParentMsg::StartSession)?;
            match read_frame::<_, WorkerMsg>(&mut reader, true)? {
                Some(WorkerMsg::Ready { pid }) => Ok(pid),
                Some(WorkerMsg::Fatal { message }) => Err(io::Error::other(format!(
                    "worker fatal during startup: {}",
                    mounts.sanitize_error(&message)
                ))),
                Some(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected WorkerMsg::Ready handshake",
                )),
                None => Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "worker exited before Ready",
                )),
            }
        })();

        stop_watchdog(&done_flag, &guard, watchdog_handle);
        guard.drain_oom_events();

        match handshake {
            Ok(worker_pid)
                if kill_reason.load(Ordering::SeqCst) == KILL_NONE && !guard.is_oom_violated() =>
            {
                Ok(Self {
                    input_mounts,
                    mounts,
                    max_process_memory_bytes,
                    worker_pid,
                    process: SessionProcess {
                        child: Some(child),
                        guard: Some(guard),
                        child_stdin: Some(child_stdin),
                        child_stdout: Some(reader),
                        stderr_handle,
                    },
                    checkpoint_vault: ParentCheckpointVault::default(),
                    rollback_pending: false,
                    background_cleanup: false,
                })
            }
            handshake_res => {
                drop(child_stdin);
                drop(reader);
                guard.terminate();
                let oom_violated = guard.is_oom_violated();
                let peak_mem = guard.peak_memory_bytes();
                let exit_status = reap_child_immediate(&mut child, &guard);
                let captured_stderr = stderr_handle
                    .and_then(|h| h.join().ok())
                    .unwrap_or_default();
                drop(guard);

                let reason = kill_reason.load(Ordering::SeqCst);
                if reason == KILL_CANCELLED || startup_cancel.is_cancelled() {
                    return Err(SandboxError::Cancelled);
                }
                let elapsed_ms = started.elapsed().as_millis() as u64;
                if reason == KILL_WALL_TIMEOUT {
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
                        max_process_memory_bytes,
                    )
                {
                    return Err(make_oom_error(
                        max_process_memory_bytes,
                        String::new(),
                        stats,
                    ));
                }

                let io_err = match handshake_res {
                    Err(e) => e.to_string(),
                    Ok(_) => "worker terminated during startup".into(),
                };
                let detail = format_worker_failure(
                    &io_err,
                    &captured_stderr,
                    exit_code,
                    &mounts,
                );
                Err(SandboxError::WorkerFailed {
                    message: detail,
                    stdout: String::new(),
                    stats,
                })
            }
        }
    }

    /// Returns `true` when this session's configured mounts exactly match `input_mounts`.
    #[must_use]
    pub fn mounts_match(&self, input_mounts: &[MountSpec]) -> bool {
        self.input_mounts == input_mounts
    }

    /// Checks the session handles without querying the worker's exit status.
    #[must_use]
    pub fn is_alive(&self) -> bool {
        self.process.guard.is_some()
            && self.process.child_stdin.is_some()
            && self.process.child_stdout.is_some()
    }

    /// A worker may have exited while the UI was awaiting a network retry.
    /// Leave all handles with the session for its normal background teardown.
    #[must_use]
    pub(crate) fn ready_for_retry(&mut self) -> bool {
        self.is_alive()
            && self
                .process
                .child
                .as_mut()
                .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
    }

    /// Called if Python succeeded but its staged workbook patch was rejected.
    /// No IPC on the UI thread: the next execution restores the last checkpoint.
    pub(crate) fn reject_last_exec(&mut self) {
        self.rollback_pending = true;
    }

    /// Enable before sending a live session to the UI, including through a
    /// channel whose receiver may be dropped before the result is polled.
    pub(crate) fn enable_background_cleanup(&mut self) {
        self.background_cleanup = true;
    }

    /// Executes `config.code` inside this warm `MontyRepl` session.
    ///
    /// - On normal completion or recoverable `ScriptError`, the session stays alive (`is_alive() == true`)
    ///   with only successfully committed state preserved for subsequent calls.
    /// - On `Timeout`, `MemoryLimitExceeded`, `Cancelled`, `Fatal`, or IPC failure, the Job Object
    ///   is immediately terminated and `is_alive()` becomes `false`.
    pub fn exec(
        &mut self,
        config: &SandboxConfig,
        host: &mut dyn SandboxHost,
        cancel: &SandboxCancel,
    ) -> Result<SandboxResult, SandboxError> {
        with_host_timing(config, |timing| {
            self.exec_timed(config, host, cancel, timing, None, true)
        })
    }

    fn exec_timed(
        &mut self,
        config: &SandboxConfig,
        host: &mut dyn SandboxHost,
        cancel: &SandboxCancel,
        timing: &mut HostTiming,
        preflight: Option<std::collections::BTreeSet<String>>,
        capture_checkpoint: bool,
    ) -> Result<SandboxResult, SandboxError> {
        validate_config(config)?;
        if cancel.is_cancelled() {
            let _ = self.process.teardown(true);
            return Err(SandboxError::Cancelled);
        }
        if !self.is_alive() {
            return Err(SandboxError::WorkerFailed {
                message: "sandbox session is no longer alive".into(),
                stdout: String::new(),
                stats: SandboxStats {
                    worker_pid: Some(self.worker_pid),
                    ..SandboxStats::default()
                },
            });
        }

        let started = Instant::now();
        #[cfg(test)]
        let is_preflight = preflight.is_some();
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

        let effective_proc_mem_limit = self.effective_proc_mem_limit(config);
        let guard = match self.process.guard.as_ref() {
            Some(g) => Arc::clone(g),
            None => {
                return Err(SandboxError::WorkerFailed {
                    message: "sandbox session process guard missing".into(),
                    stdout: String::new(),
                    stats: SandboxStats {
                        worker_pid: Some(self.worker_pid),
                        ..SandboxStats::default()
                    },
                });
            }
        };

        // Drain any stale IOCP notifications before attaching the fresh per-exec watchdog.
        guard.drain_oom_events();
        if guard.is_oom_violated() {
            let (_, peak_mem, _) = self.process.teardown(true);
            let stats = SandboxStats {
                elapsed_ms: started.elapsed().as_millis() as u64,
                worker_pid: Some(self.worker_pid),
                peak_process_memory_bytes: peak_mem,
                ..SandboxStats::default()
            };
            return Err(make_oom_error(effective_proc_mem_limit, String::new(), stats));
        }

        // Attach a fresh per-exec watchdog (stopped cleanly when `exec` finishes so an
        // idle warm worker sitting between AI turns is NEVER killed by watchdog).
        let done_flag = Arc::new(AtomicBool::new(false));
        let kill_reason = Arc::new(AtomicU8::new(KILL_NONE));
        let watchdog_handle = match spawn_watchdog(
            Arc::clone(&guard),
            cancel.clone(),
            started,
            wall_timeout,
            idle_timeout_ms,
            Arc::clone(&progress),
            Arc::clone(&done_flag),
            Arc::clone(&kill_reason),
        ) {
            Ok(handle) => handle,
            Err(err) => {
                drop(guard);
                self.checkpoint_vault.clear();
                let (_, peak_mem, _) = self.process.teardown(true);
                return Err(SandboxError::WorkerFailed {
                    message: format!("failed to start sandbox exec watchdog thread: {err}"),
                    stdout: String::new(),
                    stats: SandboxStats {
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        worker_pid: Some(self.worker_pid),
                        peak_process_memory_bytes: peak_mem,
                        session_reset: true,
                        ..SandboxStats::default()
                    },
                });
            }
        };

        let exec_req = build_exec_request(config, host, capture_checkpoint);
        if preflight.is_none() && !capture_checkpoint {
            self.checkpoint_vault.clear();
        }
        let request = if let Some(shadowed) = preflight {
            ParentMsg::Preflight { code: exec_req.code, shadowed }
        } else if std::mem::take(&mut self.rollback_pending) {
            ParentMsg::RollbackAndExec(exec_req)
        } else {
            ParentMsg::Exec(exec_req)
        };
        let worker_pid = self.worker_pid;

        let ipc_outcome: Result<Result<SandboxResult, SandboxError>, io::Error> = {
            let child_stdin = self.process.child_stdin.as_mut().expect("checked alive");
            let reader = self.process.child_stdout.as_mut().expect("checked alive");
            let mounts = &mut self.mounts;
            let checkpoint_vault = &mut self.checkpoint_vault;
            let mut incoming_checkpoint: Option<IncomingCheckpoint> = None;

            (|| {
                write_frame(child_stdin, &request)?;

                // Main lockstep HostCall / OsCall <-> Reply loop.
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

                    let Some(msg) = read_frame::<_, WorkerMsg>(reader, false)? else {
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
                            let reply = timing.call(host, op);
                            if cancel.is_cancelled() {
                                record_kill_reason(&kill_reason, KILL_CANCELLED);
                                guard.terminate();
                                return Ok(Err(SandboxError::Cancelled));
                            }
                            let reason = kill_reason.load(Ordering::SeqCst);
                            if reason == KILL_OOM || guard.is_oom_violated() {
                                return Ok(Err(make_oom_error(
                                    effective_proc_mem_limit,
                                    String::new(),
                                    SandboxStats {
                                        elapsed_ms: started.elapsed().as_millis() as u64,
                                        worker_pid: Some(worker_pid),
                                        peak_process_memory_bytes: guard.peak_memory_bytes(),
                                        ..SandboxStats::default()
                                    },
                                )));
                            }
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
                            send_host_reply(child_stdin, id, reply, mounts)?;
                        }
                        WorkerMsg::OsCall { id, call } => {
                            progress.touch_activity();
                            if cancel.is_cancelled() {
                                record_kill_reason(&kill_reason, KILL_CANCELLED);
                                guard.terminate();
                                return Ok(Err(SandboxError::Cancelled));
                            }
                            let ext_res = handle_parent_os_call(call, mounts, &progress, cancel);
                            if cancel.is_cancelled() {
                                record_kill_reason(&kill_reason, KILL_CANCELLED);
                                guard.terminate();
                                return Ok(Err(SandboxError::Cancelled));
                            }
                            let reason = kill_reason.load(Ordering::SeqCst);
                            if reason == KILL_OOM || guard.is_oom_violated() {
                                return Ok(Err(make_oom_error(
                                    effective_proc_mem_limit,
                                    String::new(),
                                    SandboxStats {
                                        elapsed_ms: started.elapsed().as_millis() as u64,
                                        worker_pid: Some(worker_pid),
                                        peak_process_memory_bytes: guard.peak_memory_bytes(),
                                        ..SandboxStats::default()
                                    },
                                )));
                            }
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
                            send_os_reply(child_stdin, id, ext_res)?;
                        }
                        WorkerMsg::CheckpointStoreChunk {
                            seq,
                            total_bytes,
                            data_hex,
                            is_last,
                        } => {
                            progress.touch_activity();
                            let state = incoming_checkpoint.get_or_insert_with(|| {
                                // The worker requests a rollback before sending a new
                                // checkpoint. At this point the old blob is retired.
                                checkpoint_vault.clear();
                                IncomingCheckpoint::begin(total_bytes, checkpoint_vault)
                            });
                            if seq != state.expected_seq || total_bytes != state.expected_total {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "malformed checkpoint chunk sequence from worker",
                                ));
                            }
                            state.expected_seq = state.expected_seq.saturating_add(1);
                            if !state.rejected {
                                let start = state.buf.len();
                                let end = start.saturating_add(data_hex.len() / 2);
                                if end > state.expected_total {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "checkpoint chunk stream exceeded declared total_bytes",
                                    ));
                                }
                                state.buf.resize(end, 0);
                                hex::decode_to_slice(&data_hex, &mut state.buf[start..]).map_err(
                                    |e| {
                                        io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            format!("invalid checkpoint hex chunk: {e}"),
                                        )
                                    },
                                )?;
                            }
                            if is_last {
                                let finished = incoming_checkpoint.take().expect("just inserted");
                                let accepted = if finished.rejected {
                                    false
                                } else if finished.buf.len() != finished.expected_total {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "truncated checkpoint upload from worker",
                                    ));
                                } else {
                                    finished.finish(checkpoint_vault)
                                };
                                progress.touch_activity();
                                write_frame(
                                    child_stdin,
                                    &ParentMsg::CheckpointStoreAck { accepted },
                                )?;
                            }
                        }
                        WorkerMsg::CheckpointLoadRequest => {
                            progress.touch_activity();
                            let Some(saved) = checkpoint_vault.bytes() else {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "worker requested offloaded checkpoint when parent vault is empty",
                                ));
                            };
                            stream_checkpoint_to_worker(child_stdin, saved)?;
                            progress.touch_activity();
                        }
                        WorkerMsg::Finished {
                            ok,
                            mut value_json,
                            stdout,
                            error,
                            mut stats,
                        } => {
                            // Arbitrate completion against the watchdog immediately upon receiving
                            // `Finished` so a healthy warm worker is not terminated while we
                            // sanitize outputs and return from the IPC loop.
                            done_flag.store(true, Ordering::SeqCst);
                            guard.wake_watchdog();
                            #[cfg(test)]
                            if !is_preflight {
                                watchdog_test_hooks::on_finished_before_stop(
                                    &done_flag,
                                    &kill_reason,
                                    &guard,
                                );
                            }
                            progress.touch_activity();
                            stats.worker_pid = Some(worker_pid);
                            stats.elapsed_ms = started.elapsed().as_millis() as u64;
                            stats.peak_process_memory_bytes = guard.peak_memory_bytes();

                            sanitize_json_strings(&mut value_json, mounts);
                            let sanitized_stdout = mounts.sanitize_error(&stdout);
                            let sanitized_error = error.map(|e| mounts.sanitize_error(&e));

                            // Check kernel Job Object OOM notifications even if Python tried to swallow
                            // a catchable MemoryError via `try: ... except BaseException: pass`.
                            guard.drain_oom_events();
                            let hit_os_mem_limit = guard.is_oom_violated()
                                || kill_reason.load(Ordering::SeqCst) == KILL_OOM
                                || (effective_proc_mem_limit > 0
                                    && stats
                                        .peak_process_memory_bytes
                                        .is_some_and(|peak| peak >= effective_proc_mem_limit));
                            if hit_os_mem_limit {
                                return Ok(Err(make_oom_error(
                                    effective_proc_mem_limit,
                                    sanitized_stdout,
                                    stats,
                                )));
                            }
                            return Ok(classify_finished(
                                ok,
                                value_json,
                                sanitized_stdout,
                                sanitized_error,
                                stats,
                            ));
                        }
                        WorkerMsg::Fatal { message } => {
                            let sanitized = mounts.sanitize_error(&message);
                            let stats = SandboxStats {
                                elapsed_ms: started.elapsed().as_millis() as u64,
                                worker_pid: Some(worker_pid),
                                peak_process_memory_bytes: guard.peak_memory_bytes(),
                                ..SandboxStats::default()
                            };
                            return Ok(Err(SandboxError::WorkerFailed {
                                message: format!("worker fatal: {sanitized}"),
                                stdout: String::new(),
                                stats,
                            }));
                        }
                        WorkerMsg::Ready { .. } => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "unexpected duplicate WorkerMsg::Ready",
                            ));
                        }
                    }
                }
            })()
        };

        // Always stop the per-exec watchdog BEFORE deciding whether to keep or tear down the session.
        stop_watchdog(&done_flag, &guard, watchdog_handle);
        guard.drain_oom_events();
        let oom_violated = guard.is_oom_violated();
        let reason = kill_reason.load(Ordering::SeqCst);

        match ipc_outcome {
            Ok(Ok(mut res)) => {
                if oom_violated || reason == KILL_OOM {
                    self.checkpoint_vault.clear();
                    let (_, peak_mem, _) = self.process.teardown(true);
                    let mut stats = res.stats;
                    stats.peak_process_memory_bytes = peak_mem.or(stats.peak_process_memory_bytes);
                    stats.session_reset = true;
                    return Err(make_oom_error(effective_proc_mem_limit, res.stdout, stats));
                }
                if reason == KILL_CANCELLED {
                    self.checkpoint_vault.clear();
                    let _ = self.process.teardown(true);
                    return Err(SandboxError::Cancelled);
                }
                if reason != KILL_NONE {
                    // Watchdog fired right as `Finished` landed; worker was already terminated.
                    self.checkpoint_vault.clear();
                    let _ = self.process.teardown(true);
                    res.stats.session_reset = true;
                }
                Ok(res)
            }
            Ok(Err(mut err)) => {
                // Keep session alive ONLY on recoverable `ScriptError` when watchdog did not kill worker.
                let keep_alive = matches!(err, SandboxError::ScriptError { .. })
                    && reason == KILL_NONE
                    && !oom_violated;
                if keep_alive {
                    self.reject_last_exec();
                } else {
                    self.checkpoint_vault.clear();
                    let (_, peak_mem, _) = self.process.teardown(true);
                    if oom_violated || reason == KILL_OOM {
                        let stats = SandboxStats {
                            elapsed_ms: started.elapsed().as_millis() as u64,
                            worker_pid: Some(worker_pid),
                            peak_process_memory_bytes: peak_mem,
                            session_reset: true,
                            ..SandboxStats::default()
                        };
                        return Err(make_oom_error(
                            effective_proc_mem_limit,
                            err.stdout().to_owned(),
                            stats,
                        ));
                    }
                    if let SandboxError::ScriptError { stats, .. } = &mut err {
                        stats.session_reset = true;
                    }
                }
                Err(err)
            }
            Err(io_err) => {
                self.checkpoint_vault.clear();
                let (exit_status, peak_mem, captured_stderr) = self.process.teardown(true);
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
                    worker_pid: Some(worker_pid),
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
                        effective_proc_mem_limit,
                    )
                {
                    return Err(make_oom_error(
                        effective_proc_mem_limit,
                        String::new(),
                        stats,
                    ));
                }

                let detail = format_worker_failure(
                    &io_err.to_string(),
                    &captured_stderr,
                    exit_code,
                    &self.mounts,
                );
                Err(SandboxError::WorkerFailed {
                    message: detail,
                    stdout: String::new(),
                    stats,
                })
            }
        }
    }

    fn effective_proc_mem_limit(&self, config: &SandboxConfig) -> usize {
        match (
            self.max_process_memory_bytes,
            config.limits.max_process_memory_bytes,
        ) {
            (a, b) if a > 0 && b > 0 => a.min(b),
            (a, 0) => a,
            (0, b) => b,
            _ => 0,
        }
    }
}

impl SessionProcess {
    /// Tears down the worker subprocess, closes pipes, reaps child, joins stderr, and drops Job Object.
    ///
    /// When `force_kill` is `false` and the session is still alive, sends `ParentMsg::Shutdown`
    /// first and gives the worker a brief grace window to exit cleanly before forcing termination.
    fn teardown(
        &mut self,
        force_kill: bool,
    ) -> (Option<std::process::ExitStatus>, Option<usize>, String) {
        if !force_kill && let Some(stdin) = self.child_stdin.as_mut() {
            let _ = write_frame(stdin, &ParentMsg::Shutdown);
        }
        drop(self.child_stdin.take());
        drop(self.child_stdout.take());

        let guard = self.guard.take();
        let mut child = self.child.take();

        if let Some(ref g) = guard {
            g.drain_oom_events();
            if force_kill {
                g.terminate();
            }
        }
        let peak_mem = guard.as_ref().and_then(|g| g.peak_memory_bytes());

        let exit_status = match (child.as_mut(), guard.as_ref()) {
            (Some(c), Some(g)) => {
                if force_kill {
                    reap_child_immediate(c, g)
                } else {
                    reap_child(c, g)
                }
            }
            (Some(c), None) => {
                let _ = c.kill();
                c.wait().ok()
            }
            (None, _) => None,
        };

        let captured_stderr = self
            .stderr_handle
            .take()
            .and_then(|h| h.join().ok())
            .unwrap_or_default();

        drop(guard);
        (exit_status, peak_mem, captured_stderr)
    }
}

impl Drop for SessionProcess {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.teardown(false);
        }
    }
}

impl Drop for SandboxSession {
    fn drop(&mut self) {
        if self.background_cleanup && self.process.child.is_some() {
            // If thread creation fails, dropping the closure still reaps the
            // process synchronously. A busy machine must never orphan a worker.
            let process = std::mem::take(&mut self.process);
            let _ = thread::Builder::new()
                .name("ai-sandbox-reaper".into())
                .spawn(move || drop(process));
        }
    }
}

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
    with_host_timing(config, |timing| {
        validate_config(config)?;
        if cancel.is_cancelled() {
            return Err(SandboxError::Cancelled);
        }

        let mut session = SandboxSession::spawn_internal(
            config.input_mounts.clone(),
            config.limits.max_process_memory_bytes,
            config.worker_exe.as_deref(),
            &config.worker_args,
            Some(cancel),
        )?;
        let outcome = session.exec_timed(config, host, cancel, timing, None, false);
        // Explicitly reap before returning so the worker PID is guaranteed dead.
        drop(session);
        outcome
    })
}

/// Runs the exact same worker + IPC protocol in-process over in-memory byte pipes
/// on a helper thread (no child OS process spawned). Useful for lightweight unit tests.
#[allow(dead_code)]
pub fn run_sandbox_in_process(
    config: &SandboxConfig,
    host: &mut dyn SandboxHost,
    cancel: &SandboxCancel,
) -> Result<SandboxResult, SandboxError> {
    with_host_timing(config, |timing| {
        run_in_process_timed(config, host, cancel, timing)
    })
}

fn run_in_process_timed(
    config: &SandboxConfig,
    host: &mut dyn SandboxHost,
    cancel: &SandboxCancel,
    timing: &mut HostTiming,
) -> Result<SandboxResult, SandboxError> {
    validate_config(config)?;
    if cancel.is_cancelled() {
        return Err(SandboxError::Cancelled);
    }

    let mut mounts = ReadOnlyMounts::from_specs(&config.input_mounts)
        .map_err(|err| SandboxError::InvalidConfig(err.to_string()))?;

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
            Ok(Some(WorkerMsg::Fatal { message })) => {
                return Err(SandboxError::WorkerFailed {
                    message: format!("worker fatal: {}", mounts.sanitize_error(&message)),
                    stdout: String::new(),
                    stats: SandboxStats::default(),
                });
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
                    let reply = timing.call(host, op);
                    progress.touch_activity();
                    send_host_reply(&mut parent_writer, id, reply, &mounts).map_err(|e| {
                        SandboxError::WorkerFailed {
                            message: e.to_string(),
                            stdout: String::new(),
                            stats: SandboxStats::default(),
                        }
                    })?;
                }
                WorkerMsg::OsCall { id, call } => {
                    progress.touch_activity();
                    let ext_res = handle_parent_os_call(call, &mut mounts, &progress, cancel);
                    progress.touch_activity();
                    send_os_reply(&mut parent_writer, id, ext_res).map_err(|e| {
                        SandboxError::WorkerFailed {
                            message: e.to_string(),
                            stdout: String::new(),
                            stats: SandboxStats::default(),
                        }
                    })?;
                }
                WorkerMsg::Finished {
                    ok,
                    mut value_json,
                    stdout,
                    error,
                    mut stats,
                } => {
                    progress.touch_activity();
                    stats.elapsed_ms = started.elapsed().as_millis() as u64;
                    sanitize_json_strings(&mut value_json, &mounts);
                    let sanitized_stdout = mounts.sanitize_error(&stdout);
                    let sanitized_error = error.map(|e| mounts.sanitize_error(&e));
                    return classify_finished(
                        ok,
                        value_json,
                        sanitized_stdout,
                        sanitized_error,
                        stats,
                    );
                }
                WorkerMsg::Fatal { message } => {
                    return Err(SandboxError::WorkerFailed {
                        message: format!("worker fatal: {}", mounts.sanitize_error(&message)),
                        stdout: String::new(),
                        stats: SandboxStats::default(),
                    });
                }
                WorkerMsg::Ready { .. }
                | WorkerMsg::CheckpointStoreChunk { .. }
                | WorkerMsg::CheckpointLoadRequest => {
                    return Err(SandboxError::WorkerFailed {
                        message: "unexpected session-only worker frame in single-shot run".into(),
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

fn handle_parent_os_call(
    os_call: OsFunctionCall,
    mounts: &mut ReadOnlyMounts,
    progress: &SandboxProgress,
    cancel: &SandboxCancel,
) -> ExtFunctionResult {
    progress.touch_activity();
    if cancel.is_cancelled() {
        return ExtFunctionResult::Error(MontyException::new(
            ExcType::RuntimeError,
            Some("sandbox execution cancelled".into()),
        ));
    }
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
        OsFunctionCall::DateToday => match DateTimeSource::System.read().and_then(|dt| {
            local_wall_clock(dt, sheetcore::formula::functions::local_clock_offset_seconds())
        }) {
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
            let Some(local) = local_wall_clock(utc, offset_seconds.unwrap_or_else(
                sheetcore::formula::functions::local_clock_offset_seconds,
            )) else {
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
        other => {
            let res =
                match mounts.handle_os_call_with_progress(other, Some(progress), Some(cancel)) {
                    MountCallOutcome::Handled(Ok(obj)) => ExtFunctionResult::Return(obj),
                    MountCallOutcome::Handled(Err(err)) => ExtFunctionResult::Error(
                        sanitize_monty_exception(err.into_exception(), mounts),
                    ),
                    MountCallOutcome::NotHandled(unhandled) => {
                        match unhandled.no_handler_result() {
                            ExtFunctionResult::Error(exc) => {
                                ExtFunctionResult::Error(sanitize_monty_exception(exc, mounts))
                            }
                            other_res => other_res,
                        }
                    }
                };
            progress.touch_activity();
            res
        }
    }
}

fn sanitize_monty_exception(exc: MontyException, mounts: &ReadOnlyMounts) -> MontyException {
    let sanitized_msg = exc.message().map(|m| mounts.sanitize_error(m));
    MontyException::new(exc.exc_type(), sanitized_msg)
}

fn sanitize_json_strings(val: &mut JsonValue, mounts: &ReadOnlyMounts) {
    if !mounts.has_scrub_prefixes() {
        return;
    }
    sanitize_json_strings_inner(val, mounts);
}

fn sanitize_json_strings_inner(val: &mut JsonValue, mounts: &ReadOnlyMounts) {
    match val {
        JsonValue::String(s) => {
            mounts.sanitize_str_in_place(s);
        }
        JsonValue::Array(items) => {
            for item in items.iter_mut() {
                sanitize_json_strings_inner(item, mounts);
            }
        }
        JsonValue::Object(map) => {
            if map.keys().any(|k| mounts.needs_sanitize(k)) {
                let old_map = std::mem::take(map);
                for (mut k, mut v) in old_map {
                    mounts.sanitize_str_in_place(&mut k);
                    sanitize_json_strings_inner(&mut v, mounts);
                    map.insert(k, v);
                }
            } else {
                for v in map.values_mut() {
                    sanitize_json_strings_inner(v, mounts);
                }
            }
        }
        JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
    }
}

fn sanitize_range_data(data: &mut RangeData, mounts: &ReadOnlyMounts) {
    if !mounts.has_scrub_prefixes() {
        return;
    }
    mounts.sanitize_str_in_place(&mut data.sheet);
    mounts.sanitize_str_in_place(&mut data.range);
    for row in &mut data.values {
        for cell in row {
            if let RangeCellValue::Str(s) = cell {
                mounts.sanitize_str_in_place(s);
            }
        }
    }
    for (_, _, formula) in &mut data.sparse_formulas {
        mounts.sanitize_str_in_place(formula);
    }
}

fn sanitize_host_response(resp: &mut HostResponse, mounts: &ReadOnlyMounts) {
    if !mounts.has_scrub_prefixes() {
        return;
    }
    match resp {
        HostResponse::Ok { value } => sanitize_json_strings(value, mounts),
        HostResponse::RangeData(data) => sanitize_range_data(data, mounts),
        HostResponse::Err { message, .. } => {
            mounts.sanitize_str_in_place(message);
        }
    }
}

fn send_host_reply<W: Write>(
    writer: &mut W,
    id: u64,
    mut result: HostResponse,
    mounts: &ReadOnlyMounts,
) -> io::Result<()> {
    sanitize_host_response(&mut result, mounts);
    match write_frame(
        writer,
        &ParentMsg::HostReply { id, result },
    ) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => write_frame(
            writer,
            &ParentMsg::HostReply {
                id,
                result: HostResponse::value_error(format!(
                    "host call reply exceeded sandbox IPC frame limit ({e})"
                )),
            },
        ),
        Err(e) => Err(e),
    }
}

fn send_os_reply<W: Write>(
    writer: &mut W,
    id: u64,
    ext_res: ExtFunctionResult,
) -> io::Result<()> {
    let wire = OsWireResult::from_ext_result(ext_res);
    match write_frame(writer, &ParentMsg::OsReply { id, result: wire }) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::InvalidInput => write_frame(
            writer,
            &ParentMsg::OsReply {
                id,
                result: OsWireResult::Error(MontyException::new(
                    ExcType::OSError,
                    Some(format!(
                        "OS call result exceeded sandbox IPC frame limit ({e}); use host helpers (read_text/read_table/image_info) for large files"
                    )),
                )),
            },
        ),
        Err(e) => Err(e),
    }
}

fn make_oom_error(mem_limit: usize, stdout: String, stats: SandboxStats) -> SandboxError {
    let limit_mb = (mem_limit / (1024 * 1024)).max(1);
    SandboxError::MemoryLimitExceeded {
        message: format!(
            "MemoryError: 沙箱子进程超出内存上限（{limit_mb} MB），已安全终止，不影响 CELLAN 主程序"
        ),
        stdout,
        stats,
    }
}

fn format_worker_failure(
    io_err: &str,
    captured_stderr: &str,
    exit_code: Option<i32>,
    mounts: &ReadOnlyMounts,
) -> String {
    let raw = if !captured_stderr.trim().is_empty() {
        format!("{io_err}; stderr: {}", captured_stderr.trim())
    } else if let Some(code) = exit_code {
        format!("{io_err} (exit code {code})")
    } else {
        io_err.to_owned()
    };
    mounts.sanitize_error(&raw)
}

fn validate_config(config: &SandboxConfig) -> Result<(), SandboxError> {
    if config.code.len() > MAX_CODE_BYTES {
        return Err(SandboxError::InvalidConfig(format!(
            "script exceeds maximum allowed size ({MAX_CODE_BYTES} bytes)"
        )));
    }
    Ok(())
}

fn build_exec_request(
    config: &SandboxConfig,
    host: &dyn SandboxHost,
    capture_checkpoint: bool,
) -> ExecRequest {
    ExecRequest {
        code: config.code.clone(),
        limits: config.limits.clone(),
        host_functions: host.exported_functions(),
        capture_checkpoint,
    }
}

fn build_start_request(config: &SandboxConfig, host: &dyn SandboxHost) -> StartRequest {
    StartRequest {
        code: config.code.clone(),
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
    } else if message.contains("turn time limit exceeded") {
        Err(SandboxError::Timeout {
            elapsed_ms: stats.elapsed_ms,
            stdout,
            kind: TimeoutKind::Turn,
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

fn resolve_worker_command_parts(
    worker_exe: Option<&Path>,
    worker_args: &[String],
) -> Result<(PathBuf, Vec<String>, bool), SandboxError> {
    if let Some(exe) = worker_exe {
        let args = if worker_args.is_empty() {
            vec![SANDBOX_WORKER_FLAG.to_owned()]
        } else {
            worker_args.to_vec()
        };
        return Ok((exe.to_path_buf(), args, false));
    }

    let current = std::env::current_exe().map_err(|e| SandboxError::WorkerFailed {
        message: format!("failed to locate current executable: {e}"),
        stdout: String::new(),
        stats: SandboxStats::default(),
    })?;

    if !worker_args.is_empty() {
        return Ok((current, worker_args.to_vec(), false));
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
                Some(
                    STATUS_STACK_BUFFER_OVERRUN
                        | STATUS_STACK_OVERFLOW
                        | STATUS_ACCESS_VIOLATION
                        | 3
                        | 101
                )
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
) -> io::Result<thread::JoinHandle<()>> {
    #[cfg(test)]
    if let Some(err) = watchdog_test_hooks::take_spawn_failure() {
        return Err(err);
    }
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
                    JobWaitOutcome::Stopped => {
                        // Guard against stale STOP packets left in the IOCP queue from a previous exec.
                        if done_flag.load(Ordering::SeqCst) {
                            break;
                        }
                    }
                    JobWaitOutcome::Timeout | JobWaitOutcome::Other => {}
                }
            }
        })
}

fn stop_watchdog(
    done_flag: &AtomicBool,
    guard: &ProcessGuard,
    handle: thread::JoinHandle<()>,
) {
    done_flag.store(true, Ordering::SeqCst);
    guard.wake_watchdog();
    let _ = handle.join();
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
    reap_child_immediate(child, guard)
}

fn reap_child_immediate(child: &mut Child, guard: &ProcessGuard) -> Option<std::process::ExitStatus> {
    if let Ok(Some(status)) = child.try_wait() {
        return Some(status);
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

    fn assert_send<T: Send>() {}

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
        assert_send::<SandboxSession>();
        assert!(
            DEFAULT_HOST_FUNCTIONS.contains(&"export_filtered_xlsx"),
            "DEFAULT_HOST_FUNCTIONS must register export_filtered_xlsx"
        );
        assert!(
            DEFAULT_HOST_FUNCTIONS.contains(&"wb_insert_images"),
            "DEFAULT_HOST_FUNCTIONS must register wb_insert_images"
        );

        let legacy_stats: SandboxStats = serde_json::from_value(json!({
            "elapsed_ms": 7, "suspensions": 2, "host_calls": 1, "os_calls": 0
        }))
        .unwrap();
        assert_eq!(legacy_stats.host_elapsed_ms, 0);
        assert_eq!(legacy_stats.checkpoint_dumps, 0);

        // ExecRequest backward compatibility: missing `capture_checkpoint` defaults to true.
        let legacy_exec: ExecRequest = serde_json::from_value(json!({
            "code": "1 + 1",
            "limits": SandboxLimits::default(),
            "host_functions": []
        }))
        .unwrap();
        assert!(legacy_exec.capture_checkpoint);

        // RangeData backward compatibility: omitted `sparse_formulas` and `include_formulas`.
        let legacy_range: RangeData = serde_json::from_value(json!({
            "sheet": "S1",
            "range": "A1:A1",
            "start_row": 1,
            "start_col": 1,
            "rows": 1,
            "cols": 1,
            "values": [[42]]
        }))
        .unwrap();
        assert!(legacy_range.sparse_formulas.is_empty());
        assert!(legacy_range.include_formulas);

        let limits = SandboxLimits::default();
        assert_eq!(limits.wall_timeout_ms, 300_000);
        assert_eq!(limits.idle_timeout_ms, DEFAULT_IDLE_TIMEOUT_MS);
        assert_eq!(limits.idle_timeout_ms, 45_000);
        assert_eq!(limits.max_feed_duration_ms, 90_000);
        assert_eq!(limits.max_turn_duration_ms, DEFAULT_TURN_TIMEOUT_MS);
        assert_eq!(limits.max_turn_duration_ms, 30_000);
        assert_eq!(limits.max_suspensions, 50_000);

        let monty_limits = limits.to_monty_resource_limits();
        assert_eq!(monty_limits.max_feed_duration, Some(Duration::from_millis(90_000)));
        assert_eq!(monty_limits.max_turn_duration, Some(Duration::from_millis(30_000)));

        // Serde backward compatibility: legacy payload without `idle_timeout_ms` or `max_turn_duration_ms`.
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
        assert_eq!(parsed.max_turn_duration_ms, DEFAULT_TURN_TIMEOUT_MS);
        assert_eq!(parsed.wall_timeout_ms, 60_000);

        // OsWireResult serde round-trip (bytes, dict, exception, not_found).
        for wire in [
            OsWireResult::Return(MontyObject::bytes(vec![1, 2, 3, 255])),
            OsWireResult::Return(MontyObject::dict([(
                MontyObject::string("ok"),
                MontyObject::bool(true),
            )])),
            OsWireResult::Error(MontyException::new(
                ExcType::PermissionError,
                Some("denied".into()),
            )),
            OsWireResult::NotFound("import".into()),
        ] {
            let encoded = serde_json::to_string(&wire).unwrap();
            let decoded: OsWireResult = serde_json::from_str(&encoded).unwrap();
            match (wire, decoded) {
                (OsWireResult::Return(a), OsWireResult::Return(b)) => assert_eq!(a, b),
                (OsWireResult::Error(a), OsWireResult::Error(b)) => assert_eq!(a, b),
                (OsWireResult::NotFound(a), OsWireResult::NotFound(b)) => assert_eq!(a, b),
                _ => panic!("OsWireResult variant mismatch after serde round-trip"),
            }
        }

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
    fn core_warm_session_persists_state_recovers_script_error_and_dies_on_timeout() {
        let env = TestEnv::new("sbx_core_warm_session");
        let dir = env.path("mounted");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("hello.txt"), "warm-ok").unwrap();
        let mounts = mount_specs_from_paths(&[dir]);

        let mut sess = SandboxSession::spawn(mounts.clone(), 192 * 1024 * 1024)
            .expect("warm session spawn");
        assert!(sess.is_alive());
        assert!(sess.mounts_match(&mounts));
        assert!(!sess.mounts_match(&[]));

        let mut host = EchoHost { calls: 0 };
        let cancel = SandboxCancel::new();

        // Exec 1: import os + bind variable + parent-serviced OsCall.
        let r1 = sess
            .exec(
                &SandboxConfig::new(
                    "import os\nfrom pathlib import Path\nbase = 40\nPath('/input/hello.txt').read_text()\n",
                ),
                &mut host,
                &cancel,
            )
            .expect("exec 1");
        assert_eq!(r1.value, json!("warm-ok"));
        let pid1 = r1.stats.worker_pid.expect("pid1");
        assert!(sess.is_alive());

        // Exec 2: reuse `base` and `os` without re-importing, plus host call.
        let r2 = sess
            .exec(
                &SandboxConfig::new("echo_add(base, 2)['sum'] if os.path.exists('/input/hello.txt') else 0"),
                &mut host,
                &cancel,
            )
            .expect("exec 2");
        assert_eq!(r2.value, json!(42));
        assert_eq!(r2.stats.worker_pid, Some(pid1));
        assert!(sess.is_alive());

        // Exec 3: recoverable ScriptError keeps session alive & preserves state.
        let err3 = sess
            .exec(&SandboxConfig::new("raise ValueError('recoverable')"), &mut host, &cancel)
            .expect_err("exec 3 should raise ValueError");
        assert!(matches!(err3, SandboxError::ScriptError { .. }));
        assert!(sess.is_alive(), "ScriptError must keep warm session alive");

        // Exec 4: state still intact after ScriptError.
        let r4 = sess
            .exec(&SandboxConfig::new("base + 1"), &mut host, &cancel)
            .expect("exec 4");
        assert_eq!(r4.value, json!(41));
        assert_eq!(r4.stats.worker_pid, Some(pid1));

        // Exec 5: per-turn timeout terminates session and marks it dead.
        let mut timeout_cfg = SandboxConfig::new("while True:\n    pass\n");
        timeout_cfg.limits.max_turn_duration_ms = 80;
        timeout_cfg.limits.max_feed_duration_ms = 10_000;
        timeout_cfg.limits.wall_timeout_ms = 10_000;
        timeout_cfg.limits.idle_timeout_ms = 10_000;
        let err5 = sess
            .exec(&timeout_cfg, &mut host, &cancel)
            .expect_err("exec 5 should trigger turn timeout");
        assert!(
            matches!(
                err5,
                SandboxError::Timeout {
                    kind: TimeoutKind::Turn,
                    ..
                }
            ),
            "expected TimeoutKind::Turn, got: {err5:?}"
        );
        assert!(!sess.is_alive(), "Timeout must terminate warm session");
    }

    #[test]
    fn core_warm_session_rolls_back_failed_and_rejected_snippets_without_replaying_host_calls() {
        let _env = TestEnv::new("sbx_core_warm_rollback");
        let mut sess = SandboxSession::spawn(vec![], 192 * 1024 * 1024).unwrap();
        let mut host = EchoHost { calls: 0 };
        let cancel = SandboxCancel::new();
        let mut run = |session: &mut SandboxSession, code: &str| {
            session.exec(&SandboxConfig::new(code), &mut host, &cancel)
        };

        // A failed first feed must restore even an entirely empty namespace.
        let err = run(&mut sess, "uncommitted = 5\n1 / 0").unwrap_err();
        assert!(matches!(err, SandboxError::ScriptError { .. }));
        let err = run(&mut sess, "uncommitted").unwrap_err();
        assert!(matches!(err, SandboxError::ScriptError { ref message, .. }
            if message.contains("NameError")));

        let first = run(
            &mut sess,
            "import os\ntotal = echo_add(5, 5)['sum']\nitems = [1]\nalias = items\ntotal",
        )
        .unwrap();
        assert_eq!(first.value, json!(10));
        let err = run(
            &mut sess,
            "total += 100\nalias.append(99)\necho_add(1, 2)\nraise ValueError('stop')",
        )
        .unwrap_err();
        assert!(matches!(err, SandboxError::ScriptError { .. }));

        let rejected = run(&mut sess, "total += 100\nitems.append(2)\n[total, alias]").unwrap();
        assert_eq!(rejected.value, json!([110, [1, 2]]));
        sess.reject_last_exec();
        let retry = run(
            &mut sess,
            "total += 100\nalias.append(3)\n[total, items, os.path.join('a', 'b')]",
        )
        .unwrap();
        assert_eq!(retry.value, json!([110, [1, 3], "a/b"]));
        assert_eq!(retry.stats.worker_pid, first.stats.worker_pid);
        assert_eq!(run(&mut sess, "total").unwrap().value, json!(110));
        assert_eq!(host.calls, 2, "rollback must never replay prior host calls");
    }

    #[test]
    fn core_retry_checks_worker_exit_without_consuming_cleanup_handles() {
        let _env = TestEnv::new("sbx_retry_exit");
        let mut sess = SandboxSession::spawn(vec![], 192 * 1024 * 1024).unwrap();
        sess.enable_background_cleanup();
        assert!(sess.ready_for_retry());
        write_frame(
            sess.process.child_stdin.as_mut().unwrap(),
            &ParentMsg::Shutdown,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while sess.ready_for_retry() {
            assert!(Instant::now() < deadline, "worker did not exit");
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            sess.is_alive(),
            "pipes should still be owned by the session"
        );
        let child = sess.process.child.as_mut().unwrap();
        assert!(child.try_wait().unwrap().is_some());
        assert!(sess.process.stderr_handle.is_some());
    }

    #[test]
    fn core_background_cleanup_returns_before_stderr_join_and_reaps_worker() {
        use std::sync::mpsc;

        let _env = TestEnv::new("sbx_background_reap");
        let mut sess = SandboxSession::spawn(vec![], 192 * 1024 * 1024).unwrap();
        sess.enable_background_cleanup();
        #[cfg(windows)]
        let child_handle = {
            use std::os::windows::io::AsHandle;
            sess.process
                .child
                .as_ref()
                .unwrap()
                .as_handle()
                .try_clone_to_owned()
                .unwrap()
        };
        let stderr = sess.process.stderr_handle.take().unwrap();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        // Block teardown at its final join deterministically instead of relying
        // on a wall-clock threshold for a naturally fast subprocess exit.
        sess.process.stderr_handle = Some(thread::spawn(move || {
            let captured = stderr.join().unwrap();
            let _ = release_rx.recv_timeout(Duration::from_secs(10));
            done_tx.send(()).unwrap();
            captured
        }));
        let (returned_tx, returned_rx) = mpsc::channel();
        let owner = thread::spawn(move || {
            drop(sess);
            returned_tx.send(()).unwrap();
        });
        let returned = returned_rx.recv_timeout(Duration::from_secs(3));
        let _ = release_tx.send(());
        owner.join().unwrap();
        returned.expect("dropping the UI session must not wait for stderr cleanup");
        done_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("worker must close its pipes");
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
            use windows_sys::Win32::System::Threading::WaitForSingleObject;
            // SAFETY: the duplicated handle stays owned until after this bounded wait.
            let status = unsafe { WaitForSingleObject(child_handle.as_raw_handle(), 5000) };
            assert_eq!(
                status, WAIT_OBJECT_0,
                "background cleanup left a live worker"
            );
        }
    }

    #[test]
    fn core_subprocess_idle_timeout_kills_hung_worker() {
        let _env = TestEnv::new("sbx_core_idle_timeout");
        // Complete one host call so subprocess startup is finished before measuring idle spin.
        let mut cfg = SandboxConfig::new("echo_add(1, 2)\nwhile True:\n    pass\n");
        cfg.limits.idle_timeout_ms = 400;
        cfg.limits.wall_timeout_ms = 10_000;
        cfg.limits.max_feed_duration_ms = 10_000;
        cfg.limits.max_turn_duration_ms = 10_000;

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
    fn core_host_time_counts_failed_calls_and_resets_across_warm_executions() {
        struct ProbeHost(SandboxCancel);
        impl SandboxHost for ProbeHost {
            fn handle_call(&mut self, req: HostRequest) -> HostResponse {
                thread::sleep(Duration::from_millis(20));
                match req.name.as_str() {
                    "plan_image_batches" => HostResponse::ok_none(),
                    "verify_files" => {
                        if req.arg_i64(0, "cancel") == Some(1) {
                            self.0.cancel();
                        }
                        HostResponse::value_error("probe failed")
                    }
                    _ => panic!("unexpected host call"),
                }
            }
        }

        let _env = TestEnv::new("sbx_host_elapsed");
        let progress = Arc::new(SandboxProgress::new());
        let cancel = SandboxCancel::new();
        let mut host = ProbeHost(cancel.clone());
        let mut cfg = SandboxConfig::new(
            "plan_image_batches()\ntry:\n    verify_files()\nexcept ValueError:\n    pass\n42",
        );
        cfg.progress = Some(Arc::clone(&progress));
        let out = run_sandbox_in_process(&cfg, &mut host, &cancel).unwrap();
        assert_eq!(out.value, json!(42));
        assert_eq!(out.stats.host_calls, 2);
        assert!(out.stats.host_elapsed_ms >= 30);
        assert!(out.stats.host_elapsed_ms <= out.stats.elapsed_ms);
        assert_eq!(progress.host_elapsed_ms(), out.stats.host_elapsed_ms);

        let mut sess = SandboxSession::spawn(vec![], 192 * 1024 * 1024).unwrap();
        cfg.code = "verify_files()".into();
        let err = sess.exec(&cfg, &mut host, &cancel).unwrap_err();
        let SandboxError::ScriptError { stats, .. } = err else {
            panic!("expected uncaught host error");
        };
        assert!(stats.host_elapsed_ms >= 15);
        assert!(stats.host_elapsed_ms <= stats.elapsed_ms);
        assert_eq!(progress.host_elapsed_ms(), stats.host_elapsed_ms);

        cfg.code = "42".into();
        let out = sess.exec(&cfg, &mut host, &cancel).unwrap();
        assert_eq!(out.stats.host_elapsed_ms, 0);
        assert_eq!(progress.host_elapsed_ms(), 0);

        cfg.code = "verify_files(1)".into();
        let err = sess.exec(&cfg, &mut host, &cancel).unwrap_err();
        assert!(matches!(err, SandboxError::Cancelled));
        assert!(progress.host_elapsed_ms() >= 15);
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
        assert!(out.stats.host_elapsed_ms >= 500);
        assert!(out.stats.host_elapsed_ms <= out.stats.elapsed_ms);
        assert_eq!(progress.host_elapsed_ms(), out.stats.host_elapsed_ms);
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

    #[test]
    fn core_checkpoint_dump_policy_single_shot_pristine_and_hot_session() {
        let _env = TestEnv::new("sbx_core_dump_policy");
        let mut host = EchoHost { calls: 0 };
        let cancel = SandboxCancel::new();

        // 1. Single-shot subprocess & in-process runners perform 0 monty::dump calls.
        let sub_out =
            run_sandbox_subprocess(&SandboxConfig::new("echo_add(10, 5)['sum']"), &mut host, &cancel)
                .expect("single-shot subprocess");
        assert_eq!(sub_out.value, json!(15));
        assert_eq!(
            sub_out.stats.checkpoint_dumps, 0,
            "single-shot run_sandbox_subprocess must perform 0 monty::dump calls"
        );

        let inproc_out =
            run_sandbox_in_process(&SandboxConfig::new("echo_add(3, 4)['sum']"), &mut host, &cancel)
                .expect("single-shot in-process");
        assert_eq!(inproc_out.value, json!(7));
        assert_eq!(
            inproc_out.stats.checkpoint_dumps, 0,
            "single-shot run_sandbox_in_process must perform 0 monty::dump calls"
        );

        // 2. Fresh warm session: Pristine first Exec + Pristine rollbacks perform 0 dumps.
        let mut sess = SandboxSession::spawn(vec![], 192 * 1024 * 1024).unwrap();

        let err1 = sess
            .exec(&SandboxConfig::new("leaked = 999\n1 / 0"), &mut host, &cancel)
            .expect_err("first exec should raise ZeroDivisionError");
        let SandboxError::ScriptError { stats: stats1, .. } = err1 else {
            panic!("expected ScriptError, got {err1:?}");
        };
        assert_eq!(
            stats1.checkpoint_dumps, 0,
            "pristine first Exec must not call monty::dump"
        );

        // RollbackAndExec from Pristine reconstructs a fresh REPL with 0 dumps.
        let r2 = sess
            .exec(
                &SandboxConfig::new(
                    "try:\n    leaked\n    state = 'leaked'\nexcept NameError:\n    state = 'clean'\ncommitted = [1]\nstate",
                ),
                &mut host,
                &cancel,
            )
            .expect("pristine rollback exec should succeed");
        assert_eq!(r2.value, json!("clean"));
        assert_eq!(r2.stats.checkpoint_dumps, 0);

        // Host rejects that first successful exec while checkpoint is still Pristine.
        sess.reject_last_exec();
        let r3 = sess
            .exec(
                &SandboxConfig::new(
                    "try:\n    committed\n    state = 'leaked'\nexcept NameError:\n    state = 'clean'\nbase = [10]\nstate",
                ),
                &mut host,
                &cancel,
            )
            .expect("second pristine rollback should also restore clean namespace");
        assert_eq!(r3.value, json!("clean"));
        assert_eq!(r3.stats.checkpoint_dumps, 0);

        // 3. Now `base = [10]` is committed: next Exec captures 1 full dump so rollback stays sound.
        let err4 = sess
            .exec(
                &SandboxConfig::new("base.append(20)\nraise ValueError('rollback me')"),
                &mut host,
                &cancel,
            )
            .expect_err("fourth exec should raise ValueError");
        let SandboxError::ScriptError { stats: stats4, .. } = err4 else {
            panic!("expected ScriptError, got {err4:?}");
        };
        assert_eq!(
            stats4.checkpoint_dumps, 1,
            "non-pristine hot-session Exec must capture 1 checkpoint dump"
        );

        // RollbackAndExec restores [10] with 0 new dumps.
        let r5 = sess
            .exec(&SandboxConfig::new("base.append(30)\nlist(base)"), &mut host, &cancel)
            .expect("fifth exec after ScriptError rollback");
        assert_eq!(r5.value, json!([10, 30]));
        assert_eq!(r5.stats.checkpoint_dumps, 0);

        // reject_last_exec() after Finished rolls back [10, 30] to [10] again using the same immutable dump.
        sess.reject_last_exec();
        let r6 = sess
            .exec(&SandboxConfig::new("base.append(40)\nlist(base)"), &mut host, &cancel)
            .expect("sixth exec after reject_last_exec rollback");
        assert_eq!(r6.value, json!([10, 40]));
        assert_eq!(r6.stats.checkpoint_dumps, 0);

        // Committed follow-up Exec captures updated [10, 40] checkpoint (1 dump).
        let r7 = sess
            .exec(&SandboxConfig::new("list(base)"), &mut host, &cancel)
            .expect("seventh exec");
        assert_eq!(r7.value, json!([10, 40]));
        assert_eq!(r7.stats.checkpoint_dumps, 1);
    }

    #[test]
    fn core_sanitize_json_strings_in_place_scrubs_paths_without_cloning_untouched() {
        let env = TestEnv::new("sbx_core_sanitize_inplace");
        let mounted = env.path("secret_folder_abc");
        std::fs::create_dir_all(&mounted).unwrap();
        let mounts = ReadOnlyMounts::from_specs(&mount_specs_from_paths(&[mounted.clone()])).unwrap();

        let host_raw = mounted.to_string_lossy().to_string();
        let host_slash = host_raw.replace('\\', "/");
        let host_upper = host_raw.to_uppercase();

        let mut val = json!({
            "clean_str": "普通数据单元格-2026",
            "dirty_raw": format!("err at {host_raw}\\book.xlsx"),
            "dirty_slash": format!("url {host_slash}/sub/a.csv"),
            "dirty_case": format!("win {host_upper}\\DATA.XLSX"),
            "nums": [null, true, false, 42, 3.5, "short"],
            "nested": {
                format!("{host_raw}\\key"): format!("val {host_raw}\\v")
            }
        });

        let clean_str_ptr = val["clean_str"].as_str().unwrap().as_ptr();
        let nums_arr_ptr = val["nums"].as_array().unwrap().as_ptr();

        sanitize_json_strings(&mut val, &mounts);

        // Untouched String and Array buffers must NOT be reallocated/cloned.
        assert_eq!(
            val["clean_str"].as_str().unwrap().as_ptr(),
            clean_str_ptr,
            "untouched String should keep its original heap buffer"
        );
        assert_eq!(
            val["nums"].as_array().unwrap().as_ptr(),
            nums_arr_ptr,
            "Array container should be mutated in place without rebuilding Vec"
        );
        assert_eq!(val["nums"], json!([null, true, false, 42, 3.5, "short"]));

        for field in ["dirty_raw", "dirty_slash", "dirty_case"] {
            let s = val[field].as_str().unwrap();
            assert!(
                s.contains("<redacted>") && !s.to_lowercase().contains(&host_raw.to_lowercase()),
                "field `{field}` leaked host path: {s}"
            );
        }
        let nested_obj = val["nested"].as_object().unwrap();
        assert_eq!(nested_obj.len(), 1);
        let (k, v) = nested_obj.iter().next().unwrap();
        assert!(k.contains("<redacted>") && !k.to_lowercase().contains(&host_raw.to_lowercase()));
        let vs = v.as_str().unwrap();
        assert!(vs.contains("<redacted>") && !vs.to_lowercase().contains(&host_raw.to_lowercase()));

        // RangeData in-place sanitization scrubs sheet, cell strings, and sparse formulas.
        let mut resp = HostResponse::range_data(RangeData {
            sheet: format!("Sheet-{host_raw}"),
            range: "A1:B2".into(),
            start_row: 1,
            start_col: 1,
            rows: 2,
            cols: 2,
            values: vec![
                vec![
                    RangeCellValue::Str("unchanged_cell".into()),
                    RangeCellValue::Str(format!("path:{host_slash}/x.xlsx")),
                ],
                vec![RangeCellValue::Int(123), RangeCellValue::Null],
            ],
            sparse_formulas: vec![(0, 1, format!("='{host_raw}'!A1"))],
            include_formulas: true,
        });
        let untouched_cell_ptr = match &resp {
            HostResponse::RangeData(d) => match &d.values[0][0] {
                RangeCellValue::Str(s) => s.as_ptr(),
                _ => unreachable!(),
            },
            _ => unreachable!(),
        };
        sanitize_host_response(&mut resp, &mounts);
        let HostResponse::RangeData(d) = resp else {
            panic!("expected RangeData");
        };
        assert!(d.sheet.contains("<redacted>"));
        match &d.values[0][0] {
            RangeCellValue::Str(s) => {
                assert_eq!(s, "unchanged_cell");
                assert_eq!(s.as_ptr(), untouched_cell_ptr);
            }
            other => panic!("expected Str, got {other:?}"),
        }
        match &d.values[0][1] {
            RangeCellValue::Str(s) => {
                assert!(s.contains("<redacted>") && !s.to_lowercase().contains(&host_slash.to_lowercase()));
            }
            other => panic!("expected Str, got {other:?}"),
        }
        assert!(d.sparse_formulas[0].2.contains("<redacted>"));
    }

    /// F42: warm-session checkpoints offload out of the worker's 192 MiB Job
    /// Object into the parent's RAII-accounted vault (zero plaintext on disk),
    /// preserve ScriptError/reject_last_exec global rollback, and fall back
    /// safely when parent memory limits are hit.
    #[test]
    fn f42_checkpoint_offloads_to_parent_with_accounting_and_preserves_rollback() {
        let _env = TestEnv::new("sbx_f42_checkpoint_offload");

        // 1. Direct ParentCheckpointVault RAII accounting & per-session/global cap checks.
        let baseline = global_parent_checkpoint_bytes();
        {
            let mut v1 = ParentCheckpointVault::with_limits(1_000, baseline + 1_500);
            let mut v2 = ParentCheckpointVault::with_limits(1_000, baseline + 1_500);
            assert!(!v1.try_replace(vec![1u8; 1_001]), "per-session cap must reject");
            assert_eq!(v1.accounted_bytes(), 0);
            assert!(v1.try_replace(vec![2u8; 900]));
            assert_eq!(v1.accounted_bytes(), 900);
            assert!(global_parent_checkpoint_bytes() >= baseline + 900);
            // Replacing v1 releases old 900 before reserving new 900 (no 2x spike).
            assert!(v1.try_replace(vec![3u8; 900]));
            assert_eq!(v1.accounted_bytes(), 900);
            // v2 requesting 700 would exceed baseline + 1500.
            assert!(!v2.try_replace(vec![4u8; 700]), "global cap must reject");
            assert_eq!(v2.accounted_bytes(), 0);
            assert!(v2.try_replace(vec![5u8; 500]));
            assert_eq!(v2.accounted_bytes(), 500);
        }
        assert_eq!(
            global_parent_checkpoint_bytes(),
            baseline,
            "dropping vaults must release 100% of accounted checkpoint bytes"
        );

        // 2. End-to-end warm SandboxSession: 2nd+ exec offloads checkpoint bytes to parent.
        let mut host = EchoHost { calls: 0 };
        let cancel = SandboxCancel::new();
        let before_sess = global_parent_checkpoint_bytes();
        let mut sess = SandboxSession::spawn(vec![], 192 * 1024 * 1024).unwrap();

        // First exec is Pristine: 0 dumps, 0 parent bytes.
        let r1 = sess
            .exec(
                &SandboxConfig::new("payload = ['cell_' + str(i) for i in range(400)]\nlen(payload)"),
                &mut host,
                &cancel,
            )
            .expect("first warm exec");
        assert_eq!(r1.value, json!(400));
        assert_eq!(sess.checkpoint_vault.accounted_bytes(), 0);

        // Second exec mutates and raises ScriptError -> checkpoint offloaded to parent.
        let err2 = sess
            .exec(
                &SandboxConfig::new("payload.append('bad')\nraise RuntimeError('boom')"),
                &mut host,
                &cancel,
            )
            .expect_err("second exec raises ScriptError");
        assert!(matches!(err2, SandboxError::ScriptError { .. }));
        let offloaded_len = sess.checkpoint_vault.accounted_bytes();
        assert!(
            offloaded_len > 1_000,
            "warm checkpoint must offload into parent vault, got {offloaded_len} bytes"
        );
        assert!(global_parent_checkpoint_bytes() >= before_sess + offloaded_len);

        // RollbackAndExec reloads from parent vault and restores exact length 400.
        let r3 = sess
            .exec(
                &SandboxConfig::new("payload.append('good')\nlen(payload)"),
                &mut host,
                &cancel,
            )
            .expect("rollback exec from parent vault");
        assert_eq!(r3.value, json!(401));

        // Second consecutive rollback (reject_last_exec) reuses the same parent vault bytes.
        sess.reject_last_exec();
        let r4 = sess
            .exec(&SandboxConfig::new("len(payload)"), &mut host, &cancel)
            .expect("second rollback from same parent vault");
        assert_eq!(r4.value, json!(400));

        // Budget refusal gracefully falls back to in-worker storage without breaking rollback.
        sess.checkpoint_vault.clear();
        sess.checkpoint_vault.max_session_bytes = 16;
        let err5 = sess
            .exec(
                &SandboxConfig::new("payload.append('fallback_bad')\n1 / 0"),
                &mut host,
                &cancel,
            )
            .expect_err("fallback exec raises ZeroDivisionError");
        assert!(matches!(err5, SandboxError::ScriptError { .. }));
        assert_eq!(
            sess.checkpoint_vault.accounted_bytes(),
            0,
            "oversized checkpoint must be refused by parent vault"
        );
        let r6 = sess
            .exec(&SandboxConfig::new("len(payload)"), &mut host, &cancel)
            .expect("in-worker fallback rollback still succeeds");
        assert_eq!(r6.value, json!(400));

        drop(sess);
        assert_eq!(
            global_parent_checkpoint_bytes(),
            before_sess,
            "dropping session must release all accounted parent checkpoint bytes"
        );
    }
}

#[cfg(test)]
mod m5p2b_jobs;

#[cfg(test)]
pub(crate) mod watchdog_test_hooks {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static FAIL_SPAWN_ONCE: Cell<bool> = const { Cell::new(false) };
        static INJECT_FINISHED_KILL: Cell<u8> = const { Cell::new(KILL_NONE) };
        static LAST_FINISHED_DONE_FLAG: Cell<Option<bool>> = const { Cell::new(None) };
    }

    pub(crate) struct WatchdogHookGuard;

    impl Drop for WatchdogHookGuard {
        fn drop(&mut self) {
            FAIL_SPAWN_ONCE.with(|c| c.set(false));
            INJECT_FINISHED_KILL.with(|c| c.set(KILL_NONE));
            LAST_FINISHED_DONE_FLAG.with(|c| c.set(None));
        }
    }

    pub(crate) fn inject_spawn_failure() -> WatchdogHookGuard {
        FAIL_SPAWN_ONCE.with(|c| c.set(true));
        WatchdogHookGuard
    }

    pub(crate) fn inject_finished_wall_timeout_race() -> WatchdogHookGuard {
        LAST_FINISHED_DONE_FLAG.with(|c| c.set(None));
        INJECT_FINISHED_KILL.with(|c| c.set(KILL_WALL_TIMEOUT));
        WatchdogHookGuard
    }

    pub(crate) fn inject_finished_idle_timeout_race() -> WatchdogHookGuard {
        LAST_FINISHED_DONE_FLAG.with(|c| c.set(None));
        INJECT_FINISHED_KILL.with(|c| c.set(KILL_IDLE_TIMEOUT));
        WatchdogHookGuard
    }

    pub(crate) fn observe_finished_done_flag() -> WatchdogHookGuard {
        LAST_FINISHED_DONE_FLAG.with(|c| c.set(None));
        INJECT_FINISHED_KILL.with(|c| c.set(KILL_NONE));
        WatchdogHookGuard
    }

    pub(crate) fn last_finished_done_flag() -> Option<bool> {
        LAST_FINISHED_DONE_FLAG.with(Cell::get)
    }

    pub(super) fn take_spawn_failure() -> Option<io::Error> {
        if FAIL_SPAWN_ONCE.with(|c| c.replace(false)) {
            Some(io::Error::new(
                io::ErrorKind::WouldBlock,
                "injected watchdog spawn failure",
            ))
        } else {
            None
        }
    }

    pub(super) fn on_finished_before_stop(
        done_flag: &AtomicBool,
        kill_reason: &AtomicU8,
        guard: &ProcessGuard,
    ) {
        LAST_FINISHED_DONE_FLAG.with(|c| c.set(Some(done_flag.load(Ordering::SeqCst))));
        let injected = INJECT_FINISHED_KILL.with(|c| c.replace(KILL_NONE));
        if injected != KILL_NONE {
            record_kill_reason(kill_reason, injected);
            guard.terminate();
        }
    }
}

#[cfg(test)]
mod m5p3b_tests {
    use super::*;
    use crate::test_env::TestEnv;
    use serde_json::json;

    struct NoopHost;

    impl SandboxHost for NoopHost {
        fn handle_call(&mut self, _req: HostRequest) -> HostResponse {
            HostResponse::ok_none()
        }
    }

    #[test]
    fn m5p3b_854_finished_timeout_race_tears_down_session_and_marks_reset() {
        let _env = TestEnv::new("m5p3b-854-session-race");
        let mut host = NoopHost;
        let cancel = SandboxCancel::new();

        // 1. Clean completion signals `done_flag` immediately on `Finished` and preserves warm state.
        let mut sess = SandboxSession::spawn(Vec::new(), 192 * 1024 * 1024).unwrap();
        {
            let _obs = watchdog_test_hooks::observe_finished_done_flag();
            let res = sess
                .exec(&SandboxConfig::new("x = 41\nx + 1"), &mut host, &cancel)
                .expect("normal warm exec succeeds");
            assert_eq!(res.value, json!(42));
            assert!(!res.stats.session_reset);
            assert!(sess.is_alive());
            assert_eq!(
                watchdog_test_hooks::last_finished_done_flag(),
                Some(true),
                "done_flag must be signaled immediately upon receiving Finished"
            );
        }

        // 2. Watchdog wall timeout racing with `Finished` tears down worker AND reports session_reset.
        {
            let _race = watchdog_test_hooks::inject_finished_wall_timeout_race();
            let res = sess
                .exec(&SandboxConfig::new("x + 10"), &mut host, &cancel)
                .expect("Finished payload still returns Ok");
            assert_eq!(res.value, json!(51));
            assert!(
                res.stats.session_reset,
                "success result must report that warm session was destroyed during timeout race"
            );
            assert!(!sess.is_alive(), "destroyed session must no longer report alive");
        }

        // 3. ScriptError racing with idle timeout also tears down worker AND marks session_reset.
        let mut sess2 = SandboxSession::spawn(Vec::new(), 192 * 1024 * 1024).unwrap();
        {
            let _race = watchdog_test_hooks::inject_finished_idle_timeout_race();
            let err = sess2
                .exec(&SandboxConfig::new("1 / 0"), &mut host, &cancel)
                .expect_err("division by zero returns ScriptError");
            match err {
                SandboxError::ScriptError { stats, .. } => {
                    assert!(
                        stats.session_reset,
                        "ScriptError torn down by timeout race must report session_reset"
                    );
                }
                other => panic!("expected ScriptError, got {other:?}"),
            }
            assert!(!sess2.is_alive());
        }
    }

    #[test]
    fn m5p3b_874_watchdog_spawn_failure_aborts_startup_and_exec_without_blocking() {
        let _env = TestEnv::new("m5p3b-874-watchdog-spawn");
        let mut host = NoopHost;
        let cancel = SandboxCancel::new();

        // 1. Startup watchdog spawn failure aborts immediately without blocking on Ready.
        let t0 = Instant::now();
        {
            let _fail = watchdog_test_hooks::inject_spawn_failure();
            let err = SandboxSession::spawn(Vec::new(), 192 * 1024 * 1024)
                .err()
                .expect("startup must fail when watchdog thread fails to spawn");
            match err {
                SandboxError::WorkerFailed { message, .. } => {
                    assert!(
                        message.contains("watchdog"),
                        "unexpected startup error: {message}"
                    );
                }
                other => panic!("expected WorkerFailed, got {other:?}"),
            }
        }
        assert!(
            t0.elapsed() < Duration::from_secs(5),
            "startup watchdog failure must abort promptly, took {:?}",
            t0.elapsed()
        );

        // 2. Exec watchdog spawn failure on a live warm session tears down the worker
        //    without sending an infinite-loop script or blocking on IPC.
        let mut sess = SandboxSession::spawn(Vec::new(), 192 * 1024 * 1024).unwrap();
        assert!(sess.is_alive());
        let t1 = Instant::now();
        {
            let _fail = watchdog_test_hooks::inject_spawn_failure();
            let mut cfg = SandboxConfig::new("while True:\n    pass\n");
            cfg.limits.max_feed_duration_ms = 60_000;
            cfg.limits.wall_timeout_ms = 60_000;
            let err = sess
                .exec(&cfg, &mut host, &cancel)
                .expect_err("exec must fail when watchdog thread fails to spawn");
            match err {
                SandboxError::WorkerFailed { message, stats, .. } => {
                    assert!(
                        message.contains("watchdog"),
                        "unexpected exec error: {message}"
                    );
                    assert!(stats.session_reset);
                }
                other => panic!("expected WorkerFailed, got {other:?}"),
            }
        }
        assert!(
            t1.elapsed() < Duration::from_secs(5),
            "exec watchdog failure must not wait for script timeout, took {:?}",
            t1.elapsed()
        );
        assert!(
            !sess.is_alive(),
            "worker must be reaped after exec watchdog spawn failure"
        );

        // 3. Normal control path still spawns and executes cleanly.
        let mut healthy = SandboxSession::spawn(Vec::new(), 192 * 1024 * 1024).unwrap();
        let res = healthy
            .exec(&SandboxConfig::new("2 + 3"), &mut host, &cancel)
            .expect("normal exec after recovery must succeed");
        assert_eq!(res.value, json!(5));
        assert!(healthy.is_alive());
    }
}
