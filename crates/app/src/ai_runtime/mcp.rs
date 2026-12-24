//! Stdio JSON-RPC 2.0 MCP (Model Context Protocol) client (`StdioMcpTransport`,
//! `McpManager`) and [`ToolRuntime`] bridge adapter (`McpToolAdapter`).
//!
//! Owned by Wave-2 worker `sandbox-mcp`.
//!
//! Design responsibilities:
//! - Spawns configured MCP server subprocesses over stdio with `CREATE_NO_WINDOW`
//!   and a Windows Job Object (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`) so closing
//!   CELLAN or dropping the transport never leaks orphan server processes.
//! - Implements standard MCP JSON-RPC 2.0 over newline-delimited stdio:
//!   `initialize`, `notifications/initialized`, `tools/list` (with cursor
//!   pagination), `tools/call`, request ID correlation, timeouts, cancellation
//!   (`notifications/cancelled`), and clean teardown via `.close()` / `.close_all()`.
//! - Adapts discovered [`McpToolSpec`] descriptors into [`ToolRuntime`] entries
//!   under deterministic `mcp__<server>__<tool>` names, mapping MCP
//!   `annotations.readOnlyHint` and `annotations.destructiveHint` to accurate
//!   [`ApprovalRequirement`] decisions for [`super::orchestrator::ToolOrchestrator`].

use std::collections::{BTreeMap, HashMap};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value as JsonValue, json};

use super::protocol::{ApprovalPolicy, ApprovalRule, RiskLevel, ToolSource};
use super::tools::ToolRouter;
use super::traits::{
    ApprovalRequirement, CancelToken, McpCallResult, McpServerConfig, McpToolBridge, McpToolSpec,
    McpTransport, ToolDefinition, ToolExecutionContext, ToolExecutionResult, ToolInvocation,
    ToolRuntime,
};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const MCP_MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const MCP_MAX_STDERR_BYTES: usize = 16 * 1024;
const MCP_MAX_TOOLS_PAGES: usize = 20;
const MCP_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(25);
const MCP_TEXT_SUMMARY_MAX_CHARS: usize = 4_096;
/// Upper bound spent waiting for a closing MCP child or reader thread inside the
/// background reaper before detaching cleanly (F56).
const MCP_CLOSE_REAP_TIMEOUT: Duration = Duration::from_secs(2);

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreatePipe(
        hreadpipe: *mut windows_sys::Win32::Foundation::HANDLE,
        hwritepipe: *mut windows_sys::Win32::Foundation::HANDLE,
        lppipeattributes: *const windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
        nsize: u32,
    ) -> i32;
}

// ============================================================================
// Windows Job Object Guard (KILL_ON_JOB_CLOSE) for MCP Subprocesses
// ============================================================================

#[cfg(windows)]
struct McpJobGuard {
    job_handle: Mutex<usize>,
}

#[cfg(windows)]
impl McpJobGuard {
    fn new() -> Result<Self, String> {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Anonymous Job Object with default security attributes.
        let job: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!("CreateJobObjectW failed (win32 error {err})"));
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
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

        Ok(Self {
            job_handle: Mutex::new(job as usize),
        })
    }

    fn assign_raw_process(&self, proc_handle: windows_sys::Win32::Foundation::HANDLE) -> Result<(), String> {
        use windows_sys::Win32::Foundation::{GetLastError, HANDLE};
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        let guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        let job = *guard as HANDLE;
        if job.is_null() {
            return Err("MCP Job Object handle already closed".to_owned());
        }
        let ok_assign = unsafe { AssignProcessToJobObject(job, proc_handle) };
        if ok_assign == 0 {
            let err = unsafe { GetLastError() };
            return Err(format!(
                "AssignProcessToJobObject failed (win32 error {err})"
            ));
        }
        Ok(())
    }

    fn attach(child: &Child) -> Result<Self, String> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::HANDLE;
        let job = Self::new()?;
        job.assign_raw_process(child.as_raw_handle() as HANDLE)?;
        Ok(job)
    }

    fn terminate(&self) {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        let guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        if *guard != 0 {
            unsafe {
                let _ = TerminateJobObject(*guard as HANDLE, 1);
            }
        }
    }
}

#[cfg(windows)]
impl Drop for McpJobGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        let mut guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        let raw = *guard;
        *guard = 0;
        drop(guard);
        if raw != 0 {
            unsafe {
                let _ = CloseHandle(raw as HANDLE);
            }
        }
    }
}

#[cfg(windows)]
struct SpawnedWin32Mcp {
    child: ManagedMcpChild,
    job: McpJobGuard,
    stdin: std::fs::File,
    stdout: std::fs::File,
    stderr: std::fs::File,
}

#[cfg(windows)]
enum Win32McpSpawnError {
    FallbackToStdCommand,
    Fatal(String),
}

#[cfg(windows)]
fn quote_windows_arg(arg: &str) -> String {
    if !arg.is_empty() && !arg.contains([' ', '\t', '"', '\n', '\r']) {
        return arg.to_owned();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

#[cfg(windows)]
fn to_wide_null(s: &str) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(windows)]
fn build_unicode_env_block(env: &BTreeMap<String, String>) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut entries: Vec<(&String, &String)> = env.iter().collect();
    entries.sort_by(|a, b| a.0.to_ascii_uppercase().cmp(&b.0.to_ascii_uppercase()));
    let mut block = Vec::new();
    for (k, v) in entries {
        let pair = format!("{k}={v}");
        block.extend(std::ffi::OsStr::new(&pair).encode_wide());
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    block
}

/// Spawns an MCP server subprocess on Windows with `CREATE_SUSPENDED | CREATE_NO_WINDOW`,
/// assigns it into a fresh `KILL_ON_JOB_CLOSE` Job Object BEFORE its main thread runs
/// instruction 0, and only then calls `ResumeThread` (F56). Preserves piped
/// stdin/stdout/stderr, scrubbed environment, working directory, and `CREATE_NO_WINDOW`.
#[cfg(windows)]
fn spawn_mcp_in_job_windows(
    command: &str,
    args: &[String],
    cwd: Option<&std::path::Path>,
    env: &BTreeMap<String, String>,
) -> Result<SpawnedWin32Mcp, Win32McpSpawnError> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_BAD_EXE_FORMAT, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE,
        HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, STARTUPINFOW, TerminateProcess,
    };

    let job = McpJobGuard::new().map_err(Win32McpSpawnError::Fatal)?;

    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 1,
    };
    let mut stdin_r: HANDLE = std::ptr::null_mut();
    let mut stdin_w: HANDLE = std::ptr::null_mut();
    let mut stdout_r: HANDLE = std::ptr::null_mut();
    let mut stdout_w: HANDLE = std::ptr::null_mut();
    let mut stderr_r: HANDLE = std::ptr::null_mut();
    let mut stderr_w: HANDLE = std::ptr::null_mut();

    let pipes_ok = unsafe {
        CreatePipe(&mut stdin_r, &mut stdin_w, &sa, 0) != 0
            && CreatePipe(&mut stdout_r, &mut stdout_w, &sa, 0) != 0
            && CreatePipe(&mut stderr_r, &mut stderr_w, &sa, 0) != 0
            && SetHandleInformation(stdin_w, HANDLE_FLAG_INHERIT, 0) != 0
            && SetHandleInformation(stdout_r, HANDLE_FLAG_INHERIT, 0) != 0
            && SetHandleInformation(stderr_r, HANDLE_FLAG_INHERIT, 0) != 0
    };
    if !pipes_ok {
        let err = unsafe { GetLastError() };
        unsafe {
            for h in [stdin_r, stdin_w, stdout_r, stdout_w, stderr_r, stderr_w] {
                if !h.is_null() {
                    let _ = CloseHandle(h);
                }
            }
        }
        return Err(Win32McpSpawnError::Fatal(format!(
            "CreatePipe/SetHandleInformation failed (win32 error {err})"
        )));
    }

    let mut startup: STARTUPINFOW = unsafe { std::mem::zeroed() };
    startup.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    startup.dwFlags = STARTF_USESTDHANDLES;
    startup.hStdInput = stdin_r;
    startup.hStdOutput = stdout_w;
    startup.hStdError = stderr_w;

    let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let mut cmd_parts = Vec::with_capacity(args.len() + 1);
    cmd_parts.push(quote_windows_arg(command));
    for arg in args {
        cmd_parts.push(quote_windows_arg(arg));
    }
    let mut cmdline_w = to_wide_null(&cmd_parts.join(" "));
    let cwd_w = cwd.map(|p| to_wide_null(&p.to_string_lossy()));
    let cwd_ptr = cwd_w
        .as_ref()
        .map_or(std::ptr::null(), |buf| buf.as_ptr());
    let env_block = build_unicode_env_block(env);

    let ok_create = unsafe {
        CreateProcessW(
            std::ptr::null(),
            cmdline_w.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // inherit std handles
            CREATE_NO_WINDOW | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr().cast(),
            cwd_ptr,
            &startup,
            &mut proc_info,
        )
    };

    // Parent must ALWAYS close child-side pipe ends immediately.
    unsafe {
        let _ = CloseHandle(stdin_r);
        let _ = CloseHandle(stdout_w);
        let _ = CloseHandle(stderr_w);
    }

    if ok_create == 0 {
        let err = unsafe { GetLastError() };
        unsafe {
            let _ = CloseHandle(stdin_w);
            let _ = CloseHandle(stdout_r);
            let _ = CloseHandle(stderr_r);
        }
        if err == ERROR_BAD_EXE_FORMAT || err == ERROR_FILE_NOT_FOUND {
            return Err(Win32McpSpawnError::FallbackToStdCommand);
        }
        return Err(Win32McpSpawnError::Fatal(format!(
            "CreateProcessW failed (win32 error {err})"
        )));
    }

    if let Err(err) = job.assign_raw_process(proc_info.hProcess) {
        unsafe {
            let _ = TerminateProcess(proc_info.hProcess, 1);
            let _ = CloseHandle(proc_info.hThread);
            let _ = CloseHandle(proc_info.hProcess);
            let _ = CloseHandle(stdin_w);
            let _ = CloseHandle(stdout_r);
            let _ = CloseHandle(stderr_r);
        }
        return Err(Win32McpSpawnError::Fatal(err));
    }

    let resume_res = unsafe { ResumeThread(proc_info.hThread) };
    unsafe {
        let _ = CloseHandle(proc_info.hThread);
    }
    if resume_res == u32::MAX {
        let err = unsafe { GetLastError() };
        unsafe {
            let _ = TerminateProcess(proc_info.hProcess, 1);
            let _ = CloseHandle(proc_info.hProcess);
            let _ = CloseHandle(stdin_w);
            let _ = CloseHandle(stdout_r);
            let _ = CloseHandle(stderr_r);
        }
        return Err(Win32McpSpawnError::Fatal(format!(
            "ResumeThread failed (win32 error {err})"
        )));
    }

    // SAFETY: Parent exclusively owns these three pipe handles.
    let stdin = unsafe { std::fs::File::from_raw_handle(stdin_w.cast()) };
    let stdout = unsafe { std::fs::File::from_raw_handle(stdout_r.cast()) };
    let stderr = unsafe { std::fs::File::from_raw_handle(stderr_r.cast()) };

    Ok(SpawnedWin32Mcp {
        child: ManagedMcpChild::Win32Handle {
            handle: proc_info.hProcess as usize,
        },
        job,
        stdin,
        stdout,
        stderr,
    })
}

#[cfg(not(windows))]
struct McpJobGuard;

#[cfg(not(windows))]
impl McpJobGuard {
    fn attach(_child: &Child) -> Result<Self, String> {
        Ok(Self)
    }

    fn terminate(&self) {}
}

// ============================================================================
// StdioMcpTransport (JSON-RPC 2.0 over stdio or custom in-memory streams)
// ============================================================================

type PendingMap = HashMap<u64, mpsc::Sender<Result<JsonValue, String>>>;

enum ManagedMcpChild {
    Std(Child),
    #[cfg(windows)]
    Win32Handle { handle: usize },
}

impl ManagedMcpChild {
    fn kill(&mut self) {
        match self {
            Self::Std(child) => {
                let _ = child.kill();
            }
            #[cfg(windows)]
            Self::Win32Handle { handle } => {
                use windows_sys::Win32::Foundation::HANDLE;
                use windows_sys::Win32::System::Threading::TerminateProcess;
                if *handle != 0 {
                    unsafe {
                        let _ = TerminateProcess(*handle as HANDLE, 1);
                    }
                }
            }
        }
    }

    fn wait_timeout(&mut self, timeout: Duration) {
        match self {
            Self::Std(child) => {
                let deadline = Instant::now() + timeout;
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => {
                            if Instant::now() >= deadline {
                                break;
                            }
                            thread::sleep(Duration::from_millis(5));
                        }
                    }
                }
            }
            #[cfg(windows)]
            Self::Win32Handle { handle } => {
                use windows_sys::Win32::Foundation::HANDLE;
                use windows_sys::Win32::System::Threading::WaitForSingleObject;
                if *handle != 0 {
                    let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
                    unsafe {
                        let _ = WaitForSingleObject(*handle as HANDLE, ms);
                    }
                }
            }
        }
    }
}

impl Drop for ManagedMcpChild {
    fn drop(&mut self) {
        #[cfg(windows)]
        if let Self::Win32Handle { handle } = self {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
            let raw = std::mem::take(handle);
            if raw != 0 {
                unsafe {
                    let _ = CloseHandle(raw as HANDLE);
                }
            }
        }
    }
}

fn join_thread_bounded<T>(handle: thread::JoinHandle<T>, deadline: Instant) {
    loop {
        if handle.is_finished() {
            let _ = handle.join();
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            // Detach instead of blocking indefinitely if a leaked handle keeps the pipe open.
            return;
        }
        let step = (deadline - now).min(Duration::from_millis(5));
        thread::sleep(step);
    }
}

struct PendingConnectionReap {
    child: Option<ManagedMcpChild>,
    job: Option<McpJobGuard>,
    reader_handle: Option<thread::JoinHandle<()>>,
    stderr_handle: Option<thread::JoinHandle<String>>,
}

impl PendingConnectionReap {
    fn is_empty(&self) -> bool {
        self.child.is_none()
            && self.job.is_none()
            && self.reader_handle.is_none()
            && self.stderr_handle.is_none()
    }

    fn reap_bounded(mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        if let Some(mut child) = self.child.take() {
            child.kill();
            child.wait_timeout(deadline.saturating_duration_since(Instant::now()));
        }
        self.job = None;
        if let Some(handle) = self.reader_handle.take() {
            join_thread_bounded(handle, deadline);
        }
        if let Some(handle) = self.stderr_handle.take() {
            join_thread_bounded(handle, deadline);
        }
    }

    fn spawn_or_reap(self, timeout: Duration) {
        if self.is_empty() {
            return;
        }
        if let Err(err) = thread::Builder::new()
            .name("ai-mcp-reaper".into())
            .spawn(move || self.reap_bounded(timeout))
        {
            let _ = err;
            // Fallback bounded reap if OS refuses thread creation; wait is still capped.
        }
    }
}

struct ActiveConnection {
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    pending: Arc<Mutex<PendingMap>>,
    closed: Arc<AtomicBool>,
    reader_handle: Option<thread::JoinHandle<()>>,
    stderr_handle: Option<thread::JoinHandle<String>>,
    child: Option<ManagedMcpChild>,
    job: Option<McpJobGuard>,
}

impl ActiveConnection {
    fn from_io<R: Read + Send + 'static, W: Write + Send + 'static>(
        server_name: String,
        reader: R,
        writer: W,
        child: Option<ManagedMcpChild>,
        job: Option<McpJobGuard>,
        stderr_handle: Option<thread::JoinHandle<String>>,
    ) -> Result<Self, String> {
        let writer_box: Box<dyn Write + Send> = Box::new(writer);
        let writer_arc = Arc::new(Mutex::new(Some(writer_box)));
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let reader_writer = Arc::clone(&writer_arc);
        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let thread_name = format!("mcp-reader-{}", sanitize_mcp_segment(&server_name));
        let reader_handle = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                run_jsonrpc_reader_loop(
                    BufReader::new(reader),
                    reader_writer,
                    reader_pending,
                    reader_closed,
                );
            })
            .map_err(|e| format!("无法启动 MCP 读线程 ({server_name}): {e}"))?;

        Ok(Self {
            writer: writer_arc,
            pending,
            closed,
            reader_handle: Some(reader_handle),
            stderr_handle,
            child,
            job,
        })
    }

    fn write_json_line(&self, msg: &JsonValue) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("MCP 连接已关闭".to_owned());
        }
        let mut line =
            serde_json::to_vec(msg).map_err(|e| format!("JSON-RPC 编码失败：{e}"))?;
        if line.len() + 1 > MCP_MAX_LINE_BYTES {
            return Err(format!(
                "JSON-RPC 消息超过上限（{} 字节）",
                MCP_MAX_LINE_BYTES
            ));
        }
        line.push(b'\n');
        let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let Some(writer) = guard.as_mut() else {
            return Err("MCP 写入流已关闭".to_owned());
        };
        writer
            .write_all(&line)
            .and_then(|()| writer.flush())
            .map_err(|e| format!("写入 MCP 管道失败：{e}"))
    }

    /// Performs the instant, non-blocking portion of teardown (marks closed,
    /// closes stdin writer to emit EOF, terminates the Job Object, fails
    /// in-flight RPC waiters) and returns the blocking wait/join handles for
    /// bounded background reaping (F56).
    fn begin_close(&mut self) -> PendingConnectionReap {
        self.closed.store(true, Ordering::Release);
        {
            let mut guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
            let _ = guard.take();
        }
        if let Some(job) = self.job.as_ref() {
            job.terminate();
        }
        fail_all_pending(&self.pending, "MCP 连接已关闭");
        PendingConnectionReap {
            child: self.child.take(),
            job: self.job.take(),
            reader_handle: self.reader_handle.take(),
            stderr_handle: self.stderr_handle.take(),
        }
    }

    fn close_connection(&mut self) {
        self.begin_close().spawn_or_reap(MCP_CLOSE_REAP_TIMEOUT);
    }
}

impl Drop for ActiveConnection {
    fn drop(&mut self) {
        self.close_connection();
    }
}

fn fail_all_pending(pending: &Arc<Mutex<PendingMap>>, reason: &str) {
    let waiters: Vec<_> = {
        let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain().map(|(_, tx)| tx).collect()
    };
    for tx in waiters {
        let _ = tx.send(Err(reason.to_owned()));
    }
}

fn read_bounded_line<R: BufRead>(reader: &mut R, max_bytes: usize) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if buf.len().saturating_add(take) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("MCP JSON-RPC line exceeded {max_bytes} bytes"),
                ));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            break;
        }
        let n = available.len();
        if buf.len().saturating_add(n) > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("MCP JSON-RPC line exceeded {max_bytes} bytes"),
            ));
        }
        buf.extend_from_slice(available);
        reader.consume(n);
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8: {e}")))
}

fn extract_numeric_id(val: &JsonValue) -> Option<u64> {
    val.as_u64()
        .or_else(|| val.as_i64().and_then(|n| u64::try_from(n).ok()))
        .or_else(|| val.as_str().and_then(|s| s.parse::<u64>().ok()))
}

fn run_jsonrpc_reader_loop<R: BufRead>(
    mut reader: R,
    writer: Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    pending: Arc<Mutex<PendingMap>>,
    closed: Arc<AtomicBool>,
) {
    loop {
        let line = match read_bounded_line(&mut reader, MCP_MAX_LINE_BYTES) {
            Ok(Some(l)) => l,
            Ok(None) => break,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<JsonValue>(trimmed) else {
            // Skip stray non-JSON stdout banner lines emitted by noisy servers.
            continue;
        };

        let has_method = msg.get("method").and_then(JsonValue::as_str).is_some();
        let has_result_or_error = msg.get("result").is_some() || msg.get("error").is_some();

        // 1. Response correlated to a pending client request.
        if has_result_or_error
            && let Some(id) = msg.get("id").and_then(extract_numeric_id)
        {
            let waiter = {
                let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
                guard.remove(&id)
            };
            if let Some(tx) = waiter {
                let outcome = if let Some(err) = msg.get("error") {
                    let code = err.get("code").and_then(JsonValue::as_i64).unwrap_or(-1);
                    let message = err
                        .get("message")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("MCP server error");
                    Err(format!("MCP 错误 ({code}): {message}"))
                } else {
                    Ok(msg.get("result").cloned().unwrap_or(JsonValue::Null))
                };
                let _ = tx.send(outcome);
            }
            continue;
        }

        // 2. Server-initiated request (e.g. `ping`): answer promptly so server never stalls.
        if has_method && let Some(req_id) = msg.get("id") {
            let method = msg.get("method").and_then(JsonValue::as_str).unwrap_or("");
            let reply = if method == "ping" {
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "result": {}
                })
            } else {
                json!({
                    "jsonrpc": "2.0",
                    "id": req_id,
                    "error": {
                        "code": -32601,
                        "message": format!("method '{method}' not supported by CELLAN MCP client")
                    }
                })
            };
            if let Ok(mut bytes) = serde_json::to_vec(&reply) {
                bytes.push(b'\n');
                let mut guard = writer.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(w) = guard.as_mut() {
                    let _ = w.write_all(&bytes).and_then(|()| w.flush());
                }
            }
        }
    }

    closed.store(true, Ordering::Release);
    fail_all_pending(&pending, "MCP 服务器连接已关闭");
}

fn drain_mcp_stderr<R: Read>(mut pipe: R) -> String {
    let mut out = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < MCP_MAX_STDERR_BYTES {
                    let take = (MCP_MAX_STDERR_BYTES - out.len()).min(n);
                    out.extend_from_slice(&chunk[..take]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

struct TransportState {
    conn: Option<ActiveConnection>,
    initialized: bool,
    server_info: Option<JsonValue>,
}

/// Stdio newline-delimited JSON-RPC 2.0 transport connected to one MCP server.
pub struct StdioMcpTransport {
    config: McpServerConfig,
    next_id: AtomicU64,
    closed: AtomicBool,
    state: Mutex<TransportState>,
}

/// Builds a strictly allowlisted child environment for an MCP server subprocess:
/// inherits ONLY minimal OS runtime variables (`SYSTEMROOT`, `WINDIR`, `COMSPEC`,
/// `PATHEXT`, `PATH`, `TEMP`, `TMP`, `NUMBER_OF_PROCESSORS`, `PROCESSOR_ARCHITECTURE`),
/// never blindly inheriting `HOME`, `USERPROFILE`, credentials, proxies, or arbitrary
/// host variables, then overlays explicit per-server `server_env`.
#[must_use]
pub fn build_mcp_child_env(
    parent_env: &[(String, String)],
    server_env: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    const ALLOWED_OS_ENV_KEYS: &[&str] = &[
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "PATHEXT",
        "PATH",
        "TEMP",
        "TMP",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
    ];
    let mut out = BTreeMap::new();
    for (k, v) in parent_env {
        let upper = k.to_ascii_uppercase();
        if ALLOWED_OS_ENV_KEYS.contains(&upper.as_str()) {
            out.insert(upper, v.clone());
        }
    }
    for (k, v) in server_env {
        let colliding: Vec<String> = out
            .keys()
            .filter(|existing| existing.eq_ignore_ascii_case(k))
            .cloned()
            .collect();
        for old in colliding {
            out.remove(&old);
        }
        out.insert(k.clone(), v.clone());
    }
    out
}

impl StdioMcpTransport {
    #[must_use]
    pub fn new(config: McpServerConfig) -> Self {
        Self {
            config,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            state: Mutex::new(TransportState {
                conn: None,
                initialized: false,
                server_info: None,
            }),
        }
    }

    /// Creates a transport backed by explicit `Read` / `Write` streams (e.g. in-memory
    /// pipes in unit tests) without spawning an OS subprocess.
    pub fn from_streams<R, W>(
        config: McpServerConfig,
        reader: R,
        writer: W,
    ) -> Result<Self, String>
    where
        R: Read + Send + 'static,
        W: Write + Send + 'static,
    {
        let conn = ActiveConnection::from_io(config.name.clone(), reader, writer, None, None, None)?;
        Ok(Self {
            config,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            state: Mutex::new(TransportState {
                conn: Some(conn),
                initialized: false,
                server_info: None,
            }),
        })
    }

    #[must_use]
    pub fn config(&self) -> &McpServerConfig {
        &self.config
    }

    fn ensure_connected_locked(&self, state: &mut TransportState) -> Result<(), String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("MCP 连接已关闭".to_owned());
        }
        if let Some(conn) = &state.conn
            && !conn.closed.load(Ordering::Acquire)
        {
            return Ok(());
        }
        state.initialized = false;
        state.server_info = None;

        if self.config.command.trim().is_empty() {
            return Err(format!(
                "MCP 服务器「{}」未配置启动命令",
                self.config.name
            ));
        }

        let child_env = build_mcp_child_env(&std::env::vars().collect::<Vec<_>>(), &self.config.env);

        #[cfg(windows)]
        {
            match spawn_mcp_in_job_windows(
                &self.config.command,
                &self.config.args,
                self.config.cwd.as_deref(),
                &child_env,
            ) {
                Ok(spawned) => {
                    let stderr_pipe = spawned.stderr;
                    let stderr_handle = thread::Builder::new()
                        .name(format!(
                            "mcp-stderr-{}",
                            sanitize_mcp_segment(&self.config.name)
                        ))
                        .spawn(move || drain_mcp_stderr(stderr_pipe))
                        .ok();
                    let conn = ActiveConnection::from_io(
                        self.config.name.clone(),
                        spawned.stdout,
                        spawned.stdin,
                        Some(spawned.child),
                        Some(spawned.job),
                        stderr_handle,
                    )?;
                    state.conn = Some(conn);
                    return Ok(());
                }
                Err(Win32McpSpawnError::FallbackToStdCommand) => {
                    // `.bat`/`.cmd` wrappers require std `Command` shell resolution.
                }
                Err(Win32McpSpawnError::Fatal(msg)) => {
                    return Err(format!(
                        "启动 MCP 服务器「{}」({}) 失败：{msg}",
                        self.config.name, self.config.command
                    ));
                }
            }
        }

        let mut cmd = Command::new(&self.config.command);
        cmd.args(&self.config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = &self.config.cwd {
            cmd.current_dir(cwd);
        }
        cmd.env_clear();
        for (k, v) in &child_env {
            cmd.env(k, v);
        }

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| {
            format!(
                "启动 MCP 服务器「{}」({}) 失败：{e}",
                self.config.name, self.config.command
            )
        })?;

        let job = match McpJobGuard::attach(&child) {
            Ok(j) => Some(j),
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "无法将 MCP 服务器「{}」加入 Windows Job Object：{err}",
                    self.config.name
                ));
            }
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("MCP 服务器「{}」缺少 stdin 管道", self.config.name))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("MCP 服务器「{}」缺少 stdout 管道", self.config.name))?;
        let stderr_handle = child.stderr.take().and_then(|pipe| {
            thread::Builder::new()
                .name(format!("mcp-stderr-{}", sanitize_mcp_segment(&self.config.name)))
                .spawn(move || drain_mcp_stderr(pipe))
                .ok()
        });

        let conn = ActiveConnection::from_io(
            self.config.name.clone(),
            stdout,
            stdin,
            Some(ManagedMcpChild::Std(child)),
            job,
            stderr_handle,
        )?;
        state.conn = Some(conn);
        Ok(())
    }

    fn send_request_with_timeout(
        &self,
        method: &str,
        params: JsonValue,
        timeout_ms: u64,
        cancel: &CancelToken,
    ) -> Result<JsonValue, String> {
        cancel.check()?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();

        let (writer_arc, pending_arc, closed_arc) = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.ensure_connected_locked(&mut state)?;
            let conn = state.conn.as_ref().expect("connection active");
            {
                let mut pend = conn.pending.lock().unwrap_or_else(|e| e.into_inner());
                pend.insert(id, tx);
            }
            let req_msg = json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            });
            if let Err(err) = conn.write_json_line(&req_msg) {
                let mut pend = conn.pending.lock().unwrap_or_else(|e| e.into_inner());
                pend.remove(&id);
                return Err(err);
            }
            (
                Arc::clone(&conn.writer),
                Arc::clone(&conn.pending),
                Arc::clone(&conn.closed),
            )
        };

        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(50));
        loop {
            if cancel.is_cancelled() {
                {
                    let mut pend = pending_arc.lock().unwrap_or_else(|e| e.into_inner());
                    pend.remove(&id);
                }
                send_cancelled_notification(&writer_arc, &closed_arc, id, "cancelled");
                return Err("MCP 请求已取消".to_owned());
            }
            let now = Instant::now();
            if now >= deadline {
                {
                    let mut pend = pending_arc.lock().unwrap_or_else(|e| e.into_inner());
                    pend.remove(&id);
                }
                send_cancelled_notification(&writer_arc, &closed_arc, id, "timeout");
                return Err(format!(
                    "MCP 请求 '{}' 超时（{} ms）",
                    method,
                    timeout_ms.max(50)
                ));
            }
            let wait = (deadline - now).min(MCP_CANCEL_POLL_INTERVAL);
            match rx.recv_timeout(wait) {
                Ok(res) => return res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err("MCP 服务器连接已关闭".to_owned());
                }
            }
        }
    }
}

fn send_cancelled_notification(
    writer_arc: &Arc<Mutex<Option<Box<dyn Write + Send>>>>,
    closed_arc: &Arc<AtomicBool>,
    request_id: u64,
    reason: &str,
) {
    if closed_arc.load(Ordering::Acquire) {
        return;
    }
    let note = json!({
        "jsonrpc": "2.0",
        "method": "notifications/cancelled",
        "params": {
            "requestId": request_id,
            "reason": reason,
        }
    });
    if let Ok(mut bytes) = serde_json::to_vec(&note) {
        bytes.push(b'\n');
        let mut guard = writer_arc.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(w) = guard.as_mut() {
            let _ = w.write_all(&bytes).and_then(|()| w.flush());
        }
    }
}

impl McpTransport for StdioMcpTransport {
    fn server_name(&self) -> &str {
        &self.config.name
    }

    fn initialize(&self, cancel: &CancelToken) -> Result<JsonValue, String> {
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.initialized
                && state
                    .conn
                    .as_ref()
                    .is_some_and(|c| !c.closed.load(Ordering::Acquire))
                && let Some(info) = &state.server_info
            {
                return Ok(info.clone());
            }
        }

        let init_params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "CELLAN",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let result = self.send_request_with_timeout(
            "initialize",
            init_params,
            self.config.startup_timeout_ms,
            cancel,
        )?;
        self.send_notification("notifications/initialized", json!({}))?;

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.initialized = true;
        state.server_info = Some(result.clone());
        Ok(result)
    }

    fn send_request(
        &self,
        method: &str,
        params: JsonValue,
        cancel: &CancelToken,
    ) -> Result<JsonValue, String> {
        self.send_request_with_timeout(method, params, self.config.request_timeout_ms, cancel)
    }

    fn send_notification(&self, method: &str, params: JsonValue) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        self.ensure_connected_locked(&mut state)?;
        let conn = state.conn.as_ref().expect("connection active");
        let note = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        conn.write_json_line(&note)
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.initialized = false;
        state.server_info = None;
        if let Some(mut conn) = state.conn.take() {
            conn.close_connection();
        }
    }
}

impl Drop for StdioMcpTransport {
    fn drop(&mut self) {
        self.close();
    }
}

// ============================================================================
// McpManager (McpToolBridge) & McpToolAdapter (ToolRuntime)
// ============================================================================

/// Sanitizes an MCP server or tool name segment for safe `mcp__<server>__<tool>` identifiers.
#[must_use]
pub fn sanitize_mcp_segment(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() {
        "tool".to_owned()
    } else {
        cleaned
    }
}

/// Builds the canonical qualified model-facing tool name `mcp__<server>__<tool>`.
#[must_use]
pub fn qualified_mcp_tool_name(server_name: &str, tool_name: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_mcp_segment(server_name),
        sanitize_mcp_segment(tool_name)
    )
}

fn summarize_mcp_content(content: &JsonValue, structured: Option<&JsonValue>) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(arr) = content.as_array() {
        for item in arr {
            match item.get("type").and_then(JsonValue::as_str) {
                Some("text") => {
                    if let Some(txt) = item.get("text").and_then(JsonValue::as_str)
                        && !txt.trim().is_empty()
                    {
                        parts.push(txt.trim().to_owned());
                    }
                }
                Some("resource") => {
                    if let Some(txt) = item
                        .get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(JsonValue::as_str)
                        && !txt.trim().is_empty()
                    {
                        parts.push(txt.trim().to_owned());
                    } else if let Some(uri) = item
                        .get("resource")
                        .and_then(|r| r.get("uri"))
                        .and_then(JsonValue::as_str)
                    {
                        parts.push(format!("[resource: {uri}]"));
                    }
                }
                Some("image") => {
                    let mime = item
                        .get("mimeType")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("image");
                    parts.push(format!("[{mime}]"));
                }
                _ => {}
            }
        }
    }
    if parts.is_empty()
        && let Some(structured_val) = structured
        && !structured_val.is_null()
        && let Ok(serialized) = serde_json::to_string(structured_val)
    {
        parts.push(serialized);
    }
    let joined = parts.join("\n");
    if joined.chars().count() <= MCP_TEXT_SUMMARY_MAX_CHARS {
        joined
    } else {
        let mut out: String = joined.chars().take(MCP_TEXT_SUMMARY_MAX_CHARS).collect();
        out.push('…');
        out
    }
}

/// Manages configured MCP servers and exposes their tools via [`McpToolBridge`].
#[derive(Default)]
pub struct McpManager {
    configs: Vec<McpServerConfig>,
    config_by_name: BTreeMap<String, McpServerConfig>,
    transports: RwLock<BTreeMap<String, Arc<dyn McpTransport>>>,
    closed: AtomicBool,
}

impl McpManager {
    /// Creates an [`McpManager`] with lazy stdio transports for each configured server.
    #[must_use]
    pub fn new(configs: Vec<McpServerConfig>) -> Self {
        let mut config_by_name = BTreeMap::new();
        let mut transports: BTreeMap<String, Arc<dyn McpTransport>> = BTreeMap::new();
        for cfg in &configs {
            if cfg.name.trim().is_empty() {
                continue;
            }
            config_by_name.insert(cfg.name.clone(), cfg.clone());
            transports.insert(cfg.name.clone(), Arc::new(StdioMcpTransport::new(cfg.clone())));
        }
        Self {
            configs,
            config_by_name,
            transports: RwLock::new(transports),
            closed: AtomicBool::new(false),
        }
    }

    /// Creates an [`McpManager`] with caller-supplied transports (ideal for in-memory
    /// or mock stdio testing).
    #[must_use]
    pub fn with_transports(
        configs: Vec<McpServerConfig>,
        transports: BTreeMap<String, Arc<dyn McpTransport>>,
    ) -> Self {
        let mut config_by_name = BTreeMap::new();
        for cfg in &configs {
            if !cfg.name.trim().is_empty() {
                config_by_name.insert(cfg.name.clone(), cfg.clone());
            }
        }
        Self {
            configs,
            config_by_name,
            transports: RwLock::new(transports),
            closed: AtomicBool::new(false),
        }
    }

    #[must_use]
    pub fn server_configs(&self) -> &[McpServerConfig] {
        &self.configs
    }

    fn transport_for(&self, server_name: &str) -> Result<Arc<dyn McpTransport>, String> {
        let guard = self.transports.read().unwrap_or_else(|e| e.into_inner());
        guard
            .get(server_name)
            .cloned()
            .ok_or_else(|| format!("未配置名为「{server_name}」的 MCP 服务器"))
    }

    /// Discovers tools from all configured MCP servers and registers each as an
    /// [`McpToolAdapter`] inside `router` with deterministic `mcp__<server>__<tool>` names.
    pub fn register_into_router(
        self: &Arc<Self>,
        router: &ToolRouter,
        cancel: &CancelToken,
    ) -> Result<usize, String> {
        let specs = self.list_tools(cancel)?;
        let count = specs.len();
        for spec in specs {
            let adapter: Arc<dyn ToolRuntime> =
                Arc::new(McpToolAdapter::new(spec, Arc::clone(self) as Arc<dyn McpToolBridge>));
            router.register(adapter);
        }
        Ok(count)
    }
}

impl McpToolBridge for McpManager {
    fn list_tools(&self, cancel: &CancelToken) -> Result<Vec<McpToolSpec>, String> {
        if self.closed.load(Ordering::Acquire) {
            return Err("MCP 管理器已关闭".to_owned());
        }
        let snapshot: Vec<(String, Arc<dyn McpTransport>)> = {
            let guard = self.transports.read().unwrap_or_else(|e| e.into_inner());
            guard
                .iter()
                .map(|(name, t)| (name.clone(), Arc::clone(t)))
                .collect()
        };

        let mut specs = Vec::new();
        for (server_name, transport) in snapshot {
            cancel.check()?;
            if self.closed.load(Ordering::Acquire) {
                return Err("MCP 管理器已关闭".to_owned());
            }
            transport.initialize(cancel)?;
            let default_read_only = self
                .config_by_name
                .get(&server_name)
                .is_some_and(|c| c.default_read_only);

            let mut cursor: Option<String> = None;
            for _page in 0..MCP_MAX_TOOLS_PAGES {
                cancel.check()?;
                let params = match &cursor {
                    Some(c) => json!({ "cursor": c }),
                    None => json!({}),
                };
                let resp = transport.send_request("tools/list", params, cancel)?;
                if let Some(tools) = resp.get("tools").and_then(JsonValue::as_array) {
                    for tool in tools {
                        let Some(tool_name) = tool
                            .get("name")
                            .and_then(JsonValue::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let description = tool
                            .get("description")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("")
                            .to_owned();
                        let input_schema = tool
                            .get("inputSchema")
                            .filter(|v| v.is_object())
                            .cloned()
                            .unwrap_or_else(|| {
                                json!({
                                    "type": "object",
                                    "properties": {}
                                })
                            });
                        let annotations = tool.get("annotations");
                        let read_only_hint = annotations
                            .and_then(|a| a.get("readOnlyHint"))
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(default_read_only);
                        let destructive_hint = annotations
                            .and_then(|a| a.get("destructiveHint"))
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(false);

                        specs.push(McpToolSpec {
                            server_name: server_name.clone(),
                            tool_name: tool_name.to_owned(),
                            qualified_name: qualified_mcp_tool_name(&server_name, tool_name),
                            description,
                            input_schema,
                            read_only_hint,
                            destructive_hint,
                            server_default_read_only: default_read_only,
                        });
                    }
                }
                cursor = resp
                    .get("nextCursor")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
        }

        specs.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
        Ok(specs)
    }

    fn call_tool(
        &self,
        server_name: &str,
        tool_name: &str,
        arguments: JsonValue,
        cancel: &CancelToken,
    ) -> Result<McpCallResult, String> {
        cancel.check()?;
        if self.closed.load(Ordering::Acquire) {
            return Err("MCP 管理器已关闭".to_owned());
        }
        let transport = self.transport_for(server_name)?;
        transport.initialize(cancel)?;

        let normalized_args = match arguments {
            JsonValue::Null => json!({}),
            other => other,
        };
        let resp = transport.send_request(
            "tools/call",
            json!({
                "name": tool_name,
                "arguments": normalized_args,
            }),
            cancel,
        )?;

        let is_error = resp
            .get("isError")
            .and_then(JsonValue::as_bool)
            .unwrap_or(false);
        let content = resp
            .get("content")
            .cloned()
            .unwrap_or_else(|| json!([]));
        let structured = resp.get("structuredContent");
        let text_summary = summarize_mcp_content(&content, structured);

        Ok(McpCallResult {
            is_error,
            content,
            text_summary,
        })
    }

    fn close_all(&self) {
        self.closed.store(true, Ordering::Release);
        let transports: Vec<Arc<dyn McpTransport>> = {
            let guard = self.transports.read().unwrap_or_else(|e| e.into_inner());
            guard.values().cloned().collect::<Vec<_>>()
        };
        if transports.is_empty() {
            return;
        }
        // Offload `close()` across all transports to a dedicated background thread
        // so the UI thread never blocks on `self.state` mutex contention, child
        // process waits, or reader joins (F56).
        if thread::Builder::new()
            .name("ai-mcp-close".into())
            .spawn(move || {
                for transport in transports {
                    transport.close();
                }
            })
            .is_err()
        {
            // Fallback inline if OS refuses thread creation; each StdioMcpTransport::close
            // still bounds its reap wait.
            let fallback: Vec<Arc<dyn McpTransport>> = {
                let guard = self.transports.read().unwrap_or_else(|e| e.into_inner());
                guard.values().cloned().collect::<Vec<_>>()
            };
            for transport in fallback {
                transport.close();
            }
        }
    }
}

impl Drop for McpManager {
    fn drop(&mut self) {
        self.close_all();
    }
}

/// Adapts one discovered [`McpToolSpec`] into a uniform [`ToolRuntime`] registered
/// in [`ToolRouter`] and gated by [`super::orchestrator::ToolOrchestrator`].
pub struct McpToolAdapter {
    spec: McpToolSpec,
    bridge: Arc<dyn McpToolBridge>,
}

impl McpToolAdapter {
    #[must_use]
    pub fn new(spec: McpToolSpec, bridge: Arc<dyn McpToolBridge>) -> Self {
        Self { spec, bridge }
    }

    #[must_use]
    pub fn spec(&self) -> &McpToolSpec {
        &self.spec
    }
}

impl ToolRuntime for McpToolAdapter {
    fn name(&self) -> &str {
        &self.spec.qualified_name
    }

    fn source(&self) -> ToolSource {
        ToolSource::Mcp {
            server: self.spec.server_name.clone(),
        }
    }

    fn definition(&self) -> ToolDefinition {
        let description = if self.spec.description.trim().is_empty() {
            format!(
                "[MCP:{}] External tool '{}'",
                self.spec.server_name, self.spec.tool_name
            )
        } else {
            format!(
                "[MCP:{}] {}",
                self.spec.server_name,
                self.spec.description.trim()
            )
        };
        ToolDefinition {
            name: self.spec.qualified_name.clone(),
            description,
            parameters: self.spec.input_schema.clone(),
            strict: false,
        }
    }

    fn is_read_only(&self) -> bool {
        self.spec.server_default_read_only
            && self.spec.read_only_hint
            && !self.spec.destructive_hint
    }

    fn supports_parallel(&self) -> bool {
        self.is_read_only()
    }

    fn validate_arguments(&self, args: &JsonValue) -> Result<(), String> {
        let obj = match args {
            JsonValue::Null => None,
            JsonValue::Object(map) => Some(map),
            _ => {
                return Err(format!(
                    "MCP 工具 {} 参数必须为 JSON 对象",
                    self.spec.qualified_name
                ));
            }
        };
        if let Some(required) = self
            .spec
            .input_schema
            .get("required")
            .and_then(JsonValue::as_array)
        {
            for req_field in required.iter().filter_map(JsonValue::as_str) {
                let present = obj.is_some_and(|m| m.contains_key(req_field));
                if !present {
                    return Err(format!(
                        "MCP 工具 {} 缺少必填参数 '{}'",
                        self.spec.qualified_name, req_field
                    ));
                }
            }
        }
        Ok(())
    }

    fn assess_approval(
        &self,
        invocation: &ToolInvocation,
        ctx: &ToolExecutionContext<'_>,
    ) -> Result<ApprovalRequirement, String> {
        if ctx.approval_policy == ApprovalPolicy::Never {
            return Ok(ApprovalRequirement::Approved);
        }
        if self.spec.destructive_hint {
            let captured_revision = Some(ctx.host.current_revision()?);
            let detail = serde_json::to_string_pretty(&invocation.arguments).ok();
            return Ok(ApprovalRequirement::NeedsApproval {
                risk: RiskLevel::DestructiveOrExternal,
                summary: format!(
                    "外部 MCP 破坏性操作：{}.{}",
                    self.spec.server_name, self.spec.tool_name
                ),
                detail,
                suggested_rule: None,
                preview: None,
                captured_revision,
            });
        }
        // Only trust readOnlyHint to bypass confirmation when the user explicitly
        // marked this server `default_read_only == true` AND policy is not AskEveryMutation.
        if self.spec.server_default_read_only
            && self.spec.read_only_hint
            && ctx.approval_policy != ApprovalPolicy::AskEveryMutation
        {
            return Ok(ApprovalRequirement::Approved);
        }
        let captured_revision = Some(ctx.host.current_revision()?);
        let detail = serde_json::to_string_pretty(&invocation.arguments).ok();
        if self.spec.read_only_hint {
            return Ok(ApprovalRequirement::NeedsApproval {
                risk: RiskLevel::ReversibleWrite,
                summary: format!(
                    "调用外部 MCP 只读工具：{}.{}",
                    self.spec.server_name, self.spec.tool_name
                ),
                detail,
                suggested_rule: Some(ApprovalRule::ToolName {
                    tool: self.spec.qualified_name.clone(),
                }),
                preview: None,
                captured_revision,
            });
        }
        // Non-read-only external MCP action: DestructiveOrExternal with NO blanket session rule.
        Ok(ApprovalRequirement::NeedsApproval {
            risk: RiskLevel::DestructiveOrExternal,
            summary: format!(
                "调用外部 MCP 工具：{}.{}",
                self.spec.server_name, self.spec.tool_name
            ),
            detail,
            suggested_rule: None,
            preview: None,
            captured_revision,
        })
    }

    fn execute(
        &self,
        invocation: &ToolInvocation,
        ctx: &ToolExecutionContext<'_>,
    ) -> Result<ToolExecutionResult, String> {
        ctx.cancel.check()?;
        let call_res = self.bridge.call_tool(
            &self.spec.server_name,
            &self.spec.tool_name,
            invocation.arguments.clone(),
            ctx.cancel,
        )?;
        if call_res.is_error {
            let msg = if call_res.text_summary.is_empty() {
                format!(
                    "MCP 工具 {}.{} 返回错误",
                    self.spec.server_name, self.spec.tool_name
                )
            } else {
                call_res.text_summary.clone()
            };
            Ok(ToolExecutionResult {
                ok: false,
                output: json!({
                    "ok": false,
                    "error_code": "mcp_tool_error",
                    "server": self.spec.server_name,
                    "tool": self.spec.tool_name,
                    "is_error": true,
                    "content": call_res.content,
                    "text": msg,
                }),
                summary: format!(
                    "MCP 工具 {}.{} 执行失败",
                    self.spec.server_name, self.spec.tool_name
                ),
                undo_ids: Vec::new(),
                exported_files: Vec::new(),
                mutated_workbook: false,
                warnings: Vec::new(),
            })
        } else {
            let summary = if call_res.text_summary.is_empty() {
                format!(
                    "MCP 工具 {}.{} 执行完成",
                    self.spec.server_name, self.spec.tool_name
                )
            } else {
                format!(
                    "MCP {}.{}: {}",
                    self.spec.server_name,
                    self.spec.tool_name,
                    call_res.text_summary.chars().take(120).collect::<String>()
                )
            };
            Ok(ToolExecutionResult::success(
                summary,
                json!({
                    "ok": true,
                    "server": self.spec.server_name,
                    "tool": self.spec.tool_name,
                    "content": call_res.content,
                    "text": call_res.text_summary,
                }),
            ))
        }
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::Condvar;

    use super::*;
    use crate::ai_runtime::patch::{
        PatchCommitReceipt, PatchPreview, PendingRoomTxKind, WorkbookPatch,
    };
    use crate::ai_runtime::protocol::WorkbookRevision;
    use crate::ai_runtime::traits::{
        ReadQuery, SandboxSnapshot, StagedSandboxPatchBox, StaleCheckResult, WorkbookEnvSnapshot,
        WorkbookHostPort,
    };

    struct PipeInner {
        buf: VecDeque<u8>,
        writer_closed: bool,
        reader_closed: bool,
    }

    struct MemPipeWriter(Arc<(Mutex<PipeInner>, Condvar)>);
    struct MemPipeReader(Arc<(Mutex<PipeInner>, Condvar)>);

    fn mem_pipe() -> (MemPipeWriter, MemPipeReader) {
        let shared = Arc::new((
            Mutex::new(PipeInner {
                buf: VecDeque::new(),
                writer_closed: false,
                reader_closed: false,
            }),
            Condvar::new(),
        ));
        (MemPipeWriter(Arc::clone(&shared)), MemPipeReader(shared))
    }

    impl Write for MemPipeWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            let (lock, cv) = &*self.0;
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            if inner.reader_closed {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed"));
            }
            inner.buf.extend(data);
            cv.notify_all();
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for MemPipeWriter {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            inner.writer_closed = true;
            cv.notify_all();
        }
    }

    impl Read for MemPipeReader {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let (lock, cv) = &*self.0;
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            while inner.buf.is_empty() && !inner.writer_closed {
                inner = cv.wait(inner).unwrap_or_else(|e| e.into_inner());
            }
            if inner.buf.is_empty() {
                return Ok(0);
            }
            let n = out.len().min(inner.buf.len());
            for slot in &mut out[..n] {
                *slot = inner.buf.pop_front().unwrap();
            }
            Ok(n)
        }
    }

    impl Drop for MemPipeReader {
        fn drop(&mut self) {
            let (lock, cv) = &*self.0;
            let mut inner = lock.lock().unwrap_or_else(|e| e.into_inner());
            inner.reader_closed = true;
            cv.notify_all();
        }
    }

    struct DummyHost;

    impl WorkbookHostPort for DummyHost {
        fn current_revision(&self) -> Result<WorkbookRevision, String> {
            Ok(WorkbookRevision::default())
        }
        fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
            Ok(WorkbookEnvSnapshot::default())
        }
        fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
            Ok(StaleCheckResult {
                is_stale: false,
                current_revision: expected,
                reason: None,
            })
        }
        fn execute_read(
            &self,
            _query: ReadQuery,
            _cancel: &CancelToken,
        ) -> Result<JsonValue, String> {
            Ok(json!({}))
        }
        fn preview_patch(
            &self,
            _patch: &WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchPreview, String> {
            Err("unused".to_owned())
        }
        fn commit_patch(
            &self,
            _patch: WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            Err("unused".to_owned())
        }
        fn capture_sandbox_snapshot(
            &self,
            _require_calculated: bool,
            _cancel: &CancelToken,
        ) -> Result<SandboxSnapshot, String> {
            Err("unused".to_owned())
        }
        fn commit_staged_sandbox_patch(
            &self,
            _patch: StagedSandboxPatchBox,
            _expected_revision: Option<WorkbookRevision>,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            Err("unused".to_owned())
        }
        fn await_room_receipt(
            &self,
            _room_tx_id: u64,
            _kind: PendingRoomTxKind,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            Err("unused".to_owned())
        }
    }

    fn spawn_mock_mcp_server(
        c2s_r: MemPipeReader,
        mut s2c_w: MemPipeWriter,
        delay_ms_for_slow: u64,
    ) -> thread::JoinHandle<Vec<String>> {
        thread::spawn(move || {
            let mut reader = BufReader::new(c2s_r);
            let mut seen_methods = Vec::new();
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let Ok(req) = serde_json::from_str::<JsonValue>(line.trim()) else {
                    continue;
                };
                let method = req
                    .get("method")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned();
                seen_methods.push(method.clone());
                let Some(id) = req.get("id").cloned() else {
                    continue;
                };

                let reply = match method.as_str() {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": MCP_PROTOCOL_VERSION,
                            "capabilities": { "tools": {} },
                            "serverInfo": { "name": "mock-erp", "version": "1.0.0" }
                        }
                    }),
                    "tools/list" => {
                        // Also emit an unsolicited server notification before replying
                        // to prove reader loop skips notifications cleanly.
                        let note = json!({
                            "jsonrpc": "2.0",
                            "method": "notifications/message",
                            "params": { "level": "info", "data": "ready" }
                        });
                        let _ = writeln!(s2c_w, "{note}");
                        let cursor = req
                            .get("params")
                            .and_then(|p| p.get("cursor"))
                            .and_then(JsonValue::as_str);
                        if cursor.is_none() {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [
                                        {
                                            "name": "query_ledger",
                                            "description": "Read-only ERP ledger lookup",
                                            "inputSchema": {
                                                "type": "object",
                                                "properties": { "account": { "type": "string" } },
                                                "required": ["account"]
                                            },
                                            "annotations": { "readOnlyHint": true, "destructiveHint": false }
                                        },
                                        {
                                            "name": "post_voucher",
                                            "description": "Write an ERP voucher",
                                            "inputSchema": { "type": "object", "properties": {} },
                                            "annotations": { "readOnlyHint": false, "destructiveHint": false }
                                        }
                                    ],
                                    "nextCursor": "page2"
                                }
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "tools": [
                                        {
                                            "name": "purge_drafts",
                                            "description": "Delete draft records",
                                            "inputSchema": { "type": "object", "properties": {} },
                                            "annotations": { "readOnlyHint": false, "destructiveHint": true }
                                        }
                                    ]
                                }
                            })
                        }
                    }
                    "tools/call" => {
                        let name = req["params"]["name"].as_str().unwrap_or("");
                        if name == "slow_op" {
                            thread::sleep(Duration::from_millis(delay_ms_for_slow));
                        }
                        if name == "fail_op" {
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": true,
                                    "content": [{ "type": "text", "text": "ERP validation failed" }]
                                }
                            })
                        } else {
                            let acct = req["params"]["arguments"]["account"]
                                .as_str()
                                .unwrap_or("default");
                            json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "isError": false,
                                    "content": [{ "type": "text", "text": format!("balance({acct})=4200") }]
                                }
                            })
                        }
                    }
                    other => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("unknown method {other}") }
                    }),
                };
                let _ = writeln!(s2c_w, "{reply}");
                let _ = s2c_w.flush();
            }
            seen_methods
        })
    }

    fn test_server_config(name: &str, timeout_ms: u64) -> McpServerConfig {
        McpServerConfig {
            name: name.to_owned(),
            command: String::new(),
            args: Vec::new(),
            env: BTreeMap::new(),
            cwd: None,
            startup_timeout_ms: timeout_ms,
            request_timeout_ms: timeout_ms,
            default_read_only: false,
        }
    }

    #[test]
    fn mcp_handshake_paginated_discovery_tool_call_and_approval_classification() {
        let (c2s_w, c2s_r) = mem_pipe();
        let (s2c_w, s2c_r) = mem_pipe();
        let server_thread = spawn_mock_mcp_server(c2s_r, s2c_w, 0);

        let cfg = test_server_config("erp", 5_000);
        let transport: Arc<dyn McpTransport> =
            Arc::new(StdioMcpTransport::from_streams(cfg.clone(), s2c_r, c2s_w).unwrap());
        let mut map = BTreeMap::new();
        map.insert("erp".to_owned(), transport);
        let manager = Arc::new(McpManager::with_transports(vec![cfg], map));

        let router = ToolRouter::new();
        let cancel = CancelToken::new();
        let registered = manager
            .register_into_router(&router, &cancel)
            .expect("register tools");
        assert_eq!(registered, 3);

        // Deterministic sorted definitions with mcp__<server>__<tool> names.
        let names: Vec<String> = router.definitions().into_iter().map(|d| d.name).collect();
        assert_eq!(
            names,
            vec![
                "mcp__erp__post_voucher".to_owned(),
                "mcp__erp__purge_drafts".to_owned(),
                "mcp__erp__query_ledger".to_owned(),
            ]
        );

        let host = DummyHost;
        let ctx_ask = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };

        // 1. Untrusted server (default_read_only=false) declaring readOnlyHint=true
        //    MUST still prompt (with per-tool ToolName session rule option) rather than
        //    silently bypassing approval.
        let query_tool = router.get("mcp__erp__query_ledger").unwrap();
        assert!(!query_tool.is_read_only());
        assert!(!query_tool.supports_parallel());
        assert!(query_tool.validate_arguments(&json!({})).is_err());
        assert!(query_tool.validate_arguments(&json!({"account": "1001"})).is_ok());

        let query_inv = ToolInvocation {
            turn_id: 1,
            call_id: "c1".to_owned(),
            name: "mcp__erp__query_ledger".to_owned(),
            arguments: json!({"account": "1001"}),
        };
        match query_tool.assess_approval(&query_inv, &ctx_ask).unwrap() {
            ApprovalRequirement::NeedsApproval {
                risk,
                suggested_rule,
                ..
            } => {
                assert_eq!(risk, RiskLevel::ReversibleWrite);
                assert_eq!(
                    suggested_rule,
                    Some(ApprovalRule::ToolName {
                        tool: "mcp__erp__query_ledger".to_owned()
                    })
                );
            }
            other => panic!("untrusted readOnlyHint must require approval, got {other:?}"),
        }
        let res = query_tool.execute(&query_inv, &ctx_ask).unwrap();
        assert!(res.ok);
        assert_eq!(res.output["text"], json!("balance(1001)=4200"));

        // 2. Non-read-only external write MCP tool: DestructiveOrExternal with NO blanket session rule.
        let post_tool = router.get("mcp__erp__post_voucher").unwrap();
        assert!(!post_tool.is_read_only());
        assert!(!post_tool.supports_parallel());
        let post_inv = ToolInvocation {
            turn_id: 1,
            call_id: "c2".to_owned(),
            name: "mcp__erp__post_voucher".to_owned(),
            arguments: json!({}),
        };
        match post_tool.assess_approval(&post_inv, &ctx_ask).unwrap() {
            ApprovalRequirement::NeedsApproval {
                risk,
                suggested_rule,
                ..
            } => {
                assert_eq!(risk, RiskLevel::DestructiveOrExternal);
                assert!(
                    suggested_rule.is_none(),
                    "DestructiveOrExternal MCP tool must not suggest blanket session rule"
                );
            }
            other => panic!("expected NeedsApproval, got {other:?}"),
        }

        // 3. Destructive MCP tool: needs approval with NO blanket session rule suggested.
        let purge_tool = router.get("mcp__erp__purge_drafts").unwrap();
        let purge_inv = ToolInvocation {
            turn_id: 1,
            call_id: "c3".to_owned(),
            name: "mcp__erp__purge_drafts".to_owned(),
            arguments: json!({}),
        };
        match purge_tool.assess_approval(&purge_inv, &ctx_ask).unwrap() {
            ApprovalRequirement::NeedsApproval {
                risk,
                suggested_rule,
                ..
            } => {
                assert_eq!(risk, RiskLevel::DestructiveOrExternal);
                assert!(suggested_rule.is_none());
            }
            other => panic!("expected NeedsApproval for destructive tool, got {other:?}"),
        }

        // 4. ApprovalPolicy::Never approves even destructive calls.
        let ctx_never = ToolExecutionContext {
            approval_policy: ApprovalPolicy::Never,
            ..ctx_ask
        };
        assert_eq!(
            purge_tool.assess_approval(&purge_inv, &ctx_never).unwrap(),
            ApprovalRequirement::Approved
        );

        // 5. Server isError=true propagates cleanly as ok=false ToolExecutionResult.
        let err_res = manager
            .call_tool("erp", "fail_op", json!({}), &cancel)
            .expect("call_tool returns McpCallResult");
        assert!(err_res.is_error);
        assert_eq!(err_res.text_summary, "ERP validation failed");

        manager.close_all();
        let seen = server_thread.join().unwrap();
        assert!(seen.contains(&"initialize".to_owned()));
        assert!(seen.contains(&"notifications/initialized".to_owned()));
        assert!(seen.contains(&"tools/list".to_owned()));
        assert!(seen.contains(&"tools/call".to_owned()));
    }

    #[test]
    fn mcp_transport_enforces_timeout_and_cancellation() {
        // Timeout test
        let (c2s_w, c2s_r) = mem_pipe();
        let (s2c_w, s2c_r) = mem_pipe();
        let srv1 = spawn_mock_mcp_server(c2s_r, s2c_w, 800);
        let transport1 = StdioMcpTransport::from_streams(
            test_server_config("slow", 120),
            s2c_r,
            c2s_w,
        )
        .unwrap();
        let cancel1 = CancelToken::new();
        transport1.initialize(&cancel1).unwrap();
        let err = transport1
            .send_request(
                "tools/call",
                json!({"name": "slow_op", "arguments": {}}),
                &cancel1,
            )
            .unwrap_err();
        assert!(err.contains("超时"), "expected timeout error, got: {err}");
        transport1.close();
        let _ = srv1.join();

        // Cancellation test
        let (c2s_w2, c2s_r2) = mem_pipe();
        let (s2c_w2, s2c_r2) = mem_pipe();
        let srv2 = spawn_mock_mcp_server(c2s_r2, s2c_w2, 2_000);
        let transport2 = StdioMcpTransport::from_streams(
            test_server_config("cancel_srv", 10_000),
            s2c_r2,
            c2s_w2,
        )
        .unwrap();
        let cancel2 = CancelToken::new();
        transport2.initialize(&cancel2).unwrap();
        let cancel_trigger = cancel2.clone();
        let trigger_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel_trigger.cancel();
        });
        let started = Instant::now();
        let err2 = transport2
            .send_request(
                "tools/call",
                json!({"name": "slow_op", "arguments": {}}),
                &cancel2,
            )
            .unwrap_err();
        let _ = trigger_thread.join();
        assert!(err2.contains("取消"), "expected cancel error, got: {err2}");
        assert!(started.elapsed() < Duration::from_secs(1));
        transport2.close();
        let seen2 = srv2.join().unwrap();
        assert!(
            seen2.contains(&"notifications/cancelled".to_owned()),
            "expected notifications/cancelled, got {seen2:?}"
        );
    }

    #[test]
    fn mcp_real_subprocess_job_object_lifecycle_and_clean_close() {
        let Some(py) = crate::ai_runtime::os_python::detect_python_runtime(None) else {
            return;
        };
        let server_code = r#"
import json, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    if "id" not in req:
        continue
    m = req.get("method")
    if m == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "py-mcp", "version": "0.1"}}
    elif m == "tools/list":
        res = {"tools": [{"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}}, "annotations": {"readOnlyHint": True}}]}
    elif m == "tools/call":
        msg = req.get("params", {}).get("arguments", {}).get("msg", "")
        res = {"isError": False, "content": [{"type": "text", "text": f"echo:{msg}"}]}
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": res}) + "\n")
    sys.stdout.flush()
"#;
        let cfg = McpServerConfig {
            name: "py_smoke".to_owned(),
            command: py.executable.to_string_lossy().into_owned(),
            args: vec![
                "-I".to_owned(),
                "-u".to_owned(),
                "-c".to_owned(),
                server_code.to_owned(),
            ],
            env: BTreeMap::new(),
            cwd: None,
            startup_timeout_ms: 10_000,
            request_timeout_ms: 10_000,
            default_read_only: false,
        };
        let manager = Arc::new(McpManager::new(vec![cfg]));
        let router = ToolRouter::new();
        let cancel = CancelToken::new();

        let count = manager
            .register_into_router(&router, &cancel)
            .expect("subprocess MCP discovery");
        assert_eq!(count, 1);
        let res = manager
            .call_tool("py_smoke", "echo", json!({"msg": "cellan"}), &cancel)
            .expect("subprocess MCP call");
        assert!(!res.is_error);
        assert_eq!(res.text_summary, "echo:cellan");
        manager.close_all();
    }

    #[test]
    fn mcp_child_env_scrubs_sensitive_vars_and_untrusted_read_only_hint_requires_approval() {
        // 1. Strict allowlist: ONLY minimal OS runtime vars are inherited; sensitive AND
        //    arbitrary unlisted parent vars (HOME, USERPROFILE, CUSTOM_CORP_VAR, etc.) are
        //    stripped unless explicitly supplied in server_env.
        let parent = vec![
            ("PATH".to_owned(), r"C:\Windows\System32".to_owned()),
            ("SYSTEMROOT".to_owned(), r"C:\Windows".to_owned()),
            ("COMSPEC".to_owned(), r"C:\Windows\System32\cmd.exe".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-123".to_owned()),
            ("AWS_SECRET_ACCESS_KEY".to_owned(), "aws-sec".to_owned()),
            ("AZURE_OPENAI_ENDPOINT".to_owned(), "https://az".to_owned()),
            ("HTTP_PROXY".to_owned(), "http://u:p@proxy:8080".to_owned()),
            ("GITHUB_TOKEN".to_owned(), "ghp_secret".to_owned()),
            ("CELLAN_INTERNAL_KEY".to_owned(), "internal".to_owned()),
            ("USERPROFILE".to_owned(), r"C:\Users\alice".to_owned()),
            ("HOME".to_owned(), r"C:\Users\alice".to_owned()),
            ("CUSTOM_CORP_VAR".to_owned(), "leaked-internal".to_owned()),
            ("DOCKER_HOST".to_owned(), "tcp://10.0.0.5:2375".to_owned()),
        ];
        let mut server_env = BTreeMap::new();
        server_env.insert("ERP_TENANT".to_owned(), "cn-prod".to_owned());
        server_env.insert("AWS_REGION".to_owned(), "ap-east-1".to_owned());
        server_env.insert("HOME".to_owned(), r"D:\mcp-home".to_owned());

        let child = build_mcp_child_env(&parent, &server_env);
        assert_eq!(child.get("PATH").map(String::as_str), Some(r"C:\Windows\System32"));
        assert_eq!(child.get("SYSTEMROOT").map(String::as_str), Some(r"C:\Windows"));
        assert_eq!(child.get("COMSPEC").map(String::as_str), Some(r"C:\Windows\System32\cmd.exe"));
        assert_eq!(child.get("ERP_TENANT").map(String::as_str), Some("cn-prod"));
        assert_eq!(child.get("AWS_REGION").map(String::as_str), Some("ap-east-1"));
        assert_eq!(child.get("HOME").map(String::as_str), Some(r"D:\mcp-home"));
        for stripped in [
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AZURE_OPENAI_ENDPOINT",
            "HTTP_PROXY",
            "GITHUB_TOKEN",
            "CELLAN_INTERNAL_KEY",
            "USERPROFILE",
            "CUSTOM_CORP_VAR",
            "DOCKER_HOST",
        ] {
            assert!(
                !child.contains_key(stripped),
                "unlisted/sensitive parent var `{stripped}` leaked into MCP child env"
            );
        }

        // 2. Trusted read-only server (default_read_only=true) auto-approves under OnRequest,
        //    but still prompts with per-tool ToolName option under AskEveryMutation.
        let (c2s_w, c2s_r) = mem_pipe();
        let (s2c_w, s2c_r) = mem_pipe();
        let server_thread = spawn_mock_mcp_server(c2s_r, s2c_w, 0);
        let mut cfg = test_server_config("ro_erp", 5_000);
        cfg.default_read_only = true;
        let transport: Arc<dyn McpTransport> =
            Arc::new(StdioMcpTransport::from_streams(cfg.clone(), s2c_r, c2s_w).unwrap());
        let mut map = BTreeMap::new();
        map.insert("ro_erp".to_owned(), transport);
        let manager = Arc::new(McpManager::with_transports(vec![cfg], map));

        let router = ToolRouter::new();
        let cancel = CancelToken::new();
        manager.register_into_router(&router, &cancel).unwrap();
        let query_tool = router.get("mcp__ro_erp__query_ledger").unwrap();
        assert!(query_tool.is_read_only());

        let host = DummyHost;
        let inv = ToolInvocation {
            turn_id: 1,
            call_id: "ro-1".to_owned(),
            name: "mcp__ro_erp__query_ledger".to_owned(),
            arguments: json!({"account": "1001"}),
        };
        let ctx_on_req = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        assert_eq!(
            query_tool.assess_approval(&inv, &ctx_on_req).unwrap(),
            ApprovalRequirement::Approved
        );

        let ctx_ask_every = ToolExecutionContext {
            approval_policy: ApprovalPolicy::AskEveryMutation,
            ..ctx_on_req
        };
        match query_tool.assess_approval(&inv, &ctx_ask_every).unwrap() {
            ApprovalRequirement::NeedsApproval {
                risk,
                suggested_rule,
                ..
            } => {
                assert_eq!(risk, RiskLevel::ReversibleWrite);
                assert_eq!(
                    suggested_rule,
                    Some(ApprovalRule::ToolName {
                        tool: "mcp__ro_erp__query_ledger".to_owned()
                    })
                );
            }
            other => panic!("AskEveryMutation must still prompt for MCP tool, got {other:?}"),
        }

        manager.close_all();
        let _ = server_thread.join();
    }

    /// F55: linking `ai-mcp-connect` to the session stop flag via
    /// `CancelToken::with_stop_flag` aborts discovery immediately and prevents
    /// subsequent MCP servers from spawning after `close_all()`.
    #[test]
    fn mcp_connect_cancel_token_and_close_all_prevent_respawn() {
        use std::sync::atomic::AtomicUsize;

        struct ProbeTransport {
            name: String,
            init_calls: Arc<AtomicUsize>,
            entered_tx: Mutex<Option<mpsc::Sender<()>>>,
            wait_for_cancel: bool,
        }

        impl McpTransport for ProbeTransport {
            fn server_name(&self) -> &str {
                &self.name
            }

            fn initialize(&self, cancel: &CancelToken) -> Result<JsonValue, String> {
                self.init_calls.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                if self.wait_for_cancel {
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while Instant::now() < deadline {
                        if cancel.is_cancelled() {
                            return Err("MCP 请求已取消".to_owned());
                        }
                        thread::sleep(Duration::from_millis(5));
                    }
                    return Err("probe timed out".to_owned());
                }
                Ok(json!({}))
            }

            fn send_request(
                &self,
                _method: &str,
                _params: JsonValue,
                cancel: &CancelToken,
            ) -> Result<JsonValue, String> {
                cancel.check()?;
                Ok(json!({"tools": []}))
            }

            fn send_notification(&self, _method: &str, _params: JsonValue) -> Result<(), String> {
                Ok(())
            }

            fn close(&self) {}
        }

        let stopping = Arc::new(AtomicBool::new(false));
        let first_inits = Arc::new(AtomicUsize::new(0));
        let second_inits = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();

        let cfg1 = test_server_config("a_first", 5_000);
        let cfg2 = test_server_config("b_second", 5_000);
        let t1: Arc<dyn McpTransport> = Arc::new(ProbeTransport {
            name: "a_first".into(),
            init_calls: Arc::clone(&first_inits),
            entered_tx: Mutex::new(Some(entered_tx)),
            wait_for_cancel: true,
        });
        let t2: Arc<dyn McpTransport> = Arc::new(ProbeTransport {
            name: "b_second".into(),
            init_calls: Arc::clone(&second_inits),
            entered_tx: Mutex::new(None),
            wait_for_cancel: false,
        });

        let mut map = BTreeMap::new();
        map.insert("a_first".into(), t1);
        map.insert("b_second".into(), t2);
        let manager = Arc::new(McpManager::with_transports(vec![cfg1, cfg2], map));
        let router = Arc::new(ToolRouter::new());

        let bg_mgr = Arc::clone(&manager);
        let bg_router = Arc::clone(&router);
        let bg_stop = Arc::clone(&stopping);
        let handle = thread::spawn(move || {
            let cancel = CancelToken::with_stop_flag(bg_stop);
            bg_mgr.register_into_router(&bg_router, &cancel)
        });

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first server should enter initialize");
        stopping.store(true, Ordering::Release);
        manager.close_all();

        let res = handle.join().expect("discovery thread exited");
        assert!(res.is_err(), "cancelled discovery must fail cleanly");
        assert_eq!(first_inits.load(Ordering::SeqCst), 1);
        assert_eq!(
            second_inits.load(Ordering::SeqCst),
            0,
            "second server must never start after session stop/close_all"
        );

        // Even with a fresh CancelToken, closed McpManager / StdioMcpTransport never respawns.
        let fresh = CancelToken::new();
        assert!(manager.list_tools(&fresh).is_err());
        assert_eq!(second_inits.load(Ordering::SeqCst), 0);

        let closed_stdio = StdioMcpTransport::new(test_server_config("closed_stdio", 1_000));
        closed_stdio.close();
        let err = closed_stdio.initialize(&fresh).unwrap_err();
        assert!(err.contains("已关闭"), "{err}");
    }

    /// F56: `close_all()` returns without blocking the caller even when a
    /// transport's `close()` is slow, and `PendingConnectionReap::reap_bounded`
    /// respects its timeout instead of hanging when a reader never sees EOF.
    #[test]
    fn mcp_close_all_offloads_slow_cleanup_with_bounded_reap_timeout() {
        struct SlowCloseTransport {
            name: String,
            close_done: Arc<AtomicBool>,
        }

        impl McpTransport for SlowCloseTransport {
            fn server_name(&self) -> &str {
                &self.name
            }
            fn initialize(&self, _cancel: &CancelToken) -> Result<JsonValue, String> {
                Ok(json!({}))
            }
            fn send_request(
                &self,
                _method: &str,
                _params: JsonValue,
                _cancel: &CancelToken,
            ) -> Result<JsonValue, String> {
                Ok(json!({}))
            }
            fn send_notification(&self, _method: &str, _params: JsonValue) -> Result<(), String> {
                Ok(())
            }
            fn close(&self) {
                thread::sleep(Duration::from_millis(250));
                self.close_done.store(true, Ordering::Release);
            }
        }

        let close_done = Arc::new(AtomicBool::new(false));
        let cfg = test_server_config("slow_close", 1_000);
        let t: Arc<dyn McpTransport> = Arc::new(SlowCloseTransport {
            name: "slow_close".into(),
            close_done: Arc::clone(&close_done),
        });
        let mut map = BTreeMap::new();
        map.insert("slow_close".into(), t);
        let manager = McpManager::with_transports(vec![cfg], map);

        let started = Instant::now();
        manager.close_all();
        assert!(
            started.elapsed() < Duration::from_millis(120),
            "close_all() must hand off teardown to background thread without blocking UI"
        );

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while !close_done.load(Ordering::Acquire) && Instant::now() < wait_deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(close_done.load(Ordering::Acquire), "background close thread must run");

        // Bounded reap must not hang forever even if a reader thread is blocked past timeout.
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let hung_reader = thread::spawn(move || {
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        });
        let reap = PendingConnectionReap {
            child: None,
            job: None,
            reader_handle: Some(hung_reader),
            stderr_handle: None,
        };
        let t0 = Instant::now();
        reap.reap_bounded(Duration::from_millis(60));
        assert!(
            t0.elapsed() < Duration::from_millis(500),
            "reap_bounded must detach after timeout instead of hanging"
        );
        let _ = release_tx.send(());
    }

    /// F56 (Windows): MCP subprocesses start suspended, enter the Job Object
    /// before `ResumeThread`, preserve stdio pipes + `CREATE_NO_WINDOW`, and
    /// terminate even a grandchild spawned immediately on startup.
    #[cfg(windows)]
    #[test]
    fn mcp_windows_create_suspended_job_kills_immediate_grandchild() {
        use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        let Some(py) = crate::ai_runtime::os_python::detect_python_runtime(None) else {
            return;
        };
        let server_code = r#"
import json, subprocess, sys
grand = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    if "id" not in req:
        continue
    m = req.get("method")
    if m == "initialize":
        res = {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "py-gc", "version": "0.1"}}
    elif m == "tools/list":
        res = {"tools": [{"name": "pid", "description": "Get grandchild PID", "inputSchema": {"type": "object", "properties": {}}, "annotations": {"readOnlyHint": True}}]}
    elif m == "tools/call":
        res = {"isError": False, "content": [{"type": "text", "text": str(grand.pid)}]}
    else:
        res = {}
    sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": req["id"], "result": res}) + "\n")
    sys.stdout.flush()
"#;
        let cfg = McpServerConfig {
            name: "py_gc".to_owned(),
            command: py.executable.to_string_lossy().into_owned(),
            args: vec![
                "-I".to_owned(),
                "-u".to_owned(),
                "-c".to_owned(),
                server_code.to_owned(),
            ],
            env: BTreeMap::new(),
            cwd: None,
            startup_timeout_ms: 10_000,
            request_timeout_ms: 10_000,
            default_read_only: false,
        };
        let manager = Arc::new(McpManager::new(vec![cfg]));
        let router = ToolRouter::new();
        let cancel = CancelToken::new();
        assert_eq!(manager.register_into_router(&router, &cancel).unwrap(), 1);
        let res = manager.call_tool("py_gc", "pid", json!({}), &cancel).unwrap();
        let grand_pid: u32 = res.text_summary.trim().parse().expect("grandchild pid");
        let grand_handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, grand_pid) };

        let t0 = Instant::now();
        manager.close_all();
        assert!(
            t0.elapsed() < Duration::from_millis(200),
            "close_all must remain non-blocking"
        );

        if !grand_handle.is_null() {
            let wait = unsafe { WaitForSingleObject(grand_handle, 3_000) };
            unsafe {
                let _ = CloseHandle(grand_handle);
            }
            assert_eq!(
                wait, WAIT_OBJECT_0,
                "grandchild pid {grand_pid} must be terminated by the Windows Job Object"
            );
        }
    }

    #[test]
    fn mcp_tool_captures_revision_and_aborts_when_workbook_drifts_during_approval() {
        use crate::ai_runtime::orchestrator::{ApprovalPrompter, ToolOrchestrator};
        use crate::ai_runtime::protocol::{ApprovalDecision, ApprovalId, ApprovalRequest};
        use std::sync::atomic::AtomicUsize;

        struct DriftHost {
            rev: Mutex<WorkbookRevision>,
        }
        impl WorkbookHostPort for DriftHost {
            fn current_revision(&self) -> Result<WorkbookRevision, String> {
                Ok(*self.rev.lock().unwrap())
            }
            fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
                Ok(WorkbookEnvSnapshot::default())
            }
            fn check_staleness(
                &self,
                expected: WorkbookRevision,
            ) -> Result<StaleCheckResult, String> {
                let cur = *self.rev.lock().unwrap();
                Ok(StaleCheckResult {
                    is_stale: cur != expected,
                    current_revision: cur,
                    reason: (cur != expected).then(|| "workbook drifted during approval".to_owned()),
                })
            }
            fn execute_read(
                &self,
                _query: ReadQuery,
                _cancel: &CancelToken,
            ) -> Result<JsonValue, String> {
                Ok(json!({}))
            }
            fn preview_patch(
                &self,
                _patch: &WorkbookPatch,
                _cancel: &CancelToken,
            ) -> Result<PatchPreview, String> {
                Err("unused".to_owned())
            }
            fn commit_patch(
                &self,
                _patch: WorkbookPatch,
                _cancel: &CancelToken,
            ) -> Result<PatchCommitReceipt, String> {
                Err("unused".to_owned())
            }
            fn capture_sandbox_snapshot(
                &self,
                _require_calculated: bool,
                _cancel: &CancelToken,
            ) -> Result<SandboxSnapshot, String> {
                Err("unused".to_owned())
            }
            fn commit_staged_sandbox_patch(
                &self,
                _patch: StagedSandboxPatchBox,
                _expected_revision: Option<WorkbookRevision>,
                _cancel: &CancelToken,
            ) -> Result<PatchCommitReceipt, String> {
                Err("unused".to_owned())
            }
            fn await_room_receipt(
                &self,
                _room_tx_id: u64,
                _kind: PendingRoomTxKind,
                _cancel: &CancelToken,
            ) -> Result<PatchCommitReceipt, String> {
                Err("unused".to_owned())
            }
        }

        struct CountingBridge {
            calls: Arc<AtomicUsize>,
        }
        impl McpToolBridge for CountingBridge {
            fn list_tools(&self, _cancel: &CancelToken) -> Result<Vec<McpToolSpec>, String> {
                Ok(vec![
                    McpToolSpec {
                        server_name: "erp".to_owned(),
                        tool_name: "post_voucher".to_owned(),
                        qualified_name: "mcp__erp__post_voucher".to_owned(),
                        description: "post".to_owned(),
                        input_schema: json!({"type": "object"}),
                        read_only_hint: false,
                        destructive_hint: false,
                        server_default_read_only: false,
                    },
                    McpToolSpec {
                        server_name: "erp".to_owned(),
                        tool_name: "purge".to_owned(),
                        qualified_name: "mcp__erp__purge".to_owned(),
                        description: "purge".to_owned(),
                        input_schema: json!({"type": "object"}),
                        read_only_hint: false,
                        destructive_hint: true,
                        server_default_read_only: false,
                    },
                    McpToolSpec {
                        server_name: "erp".to_owned(),
                        tool_name: "query".to_owned(),
                        qualified_name: "mcp__erp__query".to_owned(),
                        description: "query".to_owned(),
                        input_schema: json!({"type": "object"}),
                        read_only_hint: true,
                        destructive_hint: false,
                        server_default_read_only: false,
                    },
                ])
            }
            fn call_tool(
                &self,
                _server: &str,
                _tool: &str,
                _args: JsonValue,
                _cancel: &CancelToken,
            ) -> Result<McpCallResult, String> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(McpCallResult {
                    is_error: false,
                    content: json!([]),
                    text_summary: "ok".to_owned(),
                })
            }
            fn close_all(&self) {}
        }

        struct DriftingPrompter {
            host: Arc<DriftHost>,
            next_id: AtomicU64,
        }
        impl ApprovalPrompter for DriftingPrompter {
            fn request_approval(&self, req: ApprovalRequest) -> Result<ApprovalDecision, String> {
                assert!(
                    req.captured_revision.is_some(),
                    "MCP approval request must capture workbook revision"
                );
                // Simulate concurrent workbook edit while user reviews confirmation card.
                self.host.rev.lock().unwrap().revision_gen += 1;
                Ok(ApprovalDecision::Approve)
            }
            fn next_approval_id(&self) -> ApprovalId {
                self.next_id.fetch_add(1, Ordering::SeqCst)
            }
        }

        let initial_rev = WorkbookRevision::new(11, 5, 2);
        let host = Arc::new(DriftHost {
            rev: Mutex::new(initial_rev),
        });
        let calls = Arc::new(AtomicUsize::new(0));
        let bridge: Arc<dyn McpToolBridge> = Arc::new(CountingBridge {
            calls: Arc::clone(&calls),
        });
        let router = ToolRouter::new();
        let cancel = CancelToken::new();
        router.register_mcp_bridge(bridge, &cancel).unwrap();

        let ctx = ToolExecutionContext {
            host: host.as_ref(),
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };

        // 1. All 3 NeedsApproval branches capture `Some(initial_rev)`.
        for name in ["mcp__erp__post_voucher", "mcp__erp__purge", "mcp__erp__query"] {
            let tool = router.get(name).unwrap();
            let inv = ToolInvocation {
                turn_id: 1,
                call_id: format!("c-{name}"),
                name: name.to_owned(),
                arguments: json!({}),
            };
            match tool.assess_approval(&inv, &ctx).unwrap() {
                ApprovalRequirement::NeedsApproval {
                    captured_revision, ..
                } => assert_eq!(
                    captured_revision,
                    Some(initial_rev),
                    "tool `{name}` must capture workbook revision"
                ),
                other => panic!("expected NeedsApproval for {name}, got {other:?}"),
            }
        }

        // 2. When workbook drifts during approval wait, orchestrator aborts with stale_revision
        //    and NEVER invokes the remote MCP server.
        let orch = ToolOrchestrator::new();
        let prompter = DriftingPrompter {
            host: Arc::clone(&host),
            next_id: AtomicU64::new(1),
        };
        let inv = ToolInvocation {
            turn_id: 1,
            call_id: "drift-1".to_owned(),
            name: "mcp__erp__post_voucher".to_owned(),
            arguments: json!({"amount": 500}),
        };
        let out = orch.execute_single(&inv, &router, &ctx, &prompter);
        assert!(!out.result.ok);
        assert_eq!(out.result.output["error_code"], json!("stale_revision"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "stale MCP tool must never execute after workbook revision drift"
        );
    }
}
