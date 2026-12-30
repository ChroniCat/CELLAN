//! Optional Windows OS-sandboxed local Python execution backend
//! (`OsPythonBackend`), using true Windows AppContainer (zero capabilities) +
//! Job Object + UI restrictions + CPython PEP 578 audit hook + framed stdio
//! JSON-lines bridge to CELLAN's [`WorkbookBridge`].
//!
//! Security & reliability model:
//! - Auto-detects or validates an explicit local Python 3.8+ runtime (skipping
//!   Windows Store app execution aliases).
//! - Spawns every execution inside a zero-capability Windows AppContainer
//!   (`CreateAppContainerProfile` / `DeriveAppContainerSidFromAppContainerName` +
//!   `STARTUPINFOEXW` + `PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES` +
//!   `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`), with `CREATE_SUSPENDED` ->
//!   `AssignProcessToJobObject` -> `ResumeThread`.
//! - Grants NTFS read/execute ACL for the AppContainer SID ONLY to the Python
//!   runtime directory and read/write ACL ONLY to the per-run `isolated_dir`
//!   — NEVER to `%USERPROFILE%`, `ai.ini`, or host mounts (all host I/O stays
//!   behind parent IPC).
//! - Fails closed if AppContainer setup fails on Windows (NEVER falls back to
//!   an unrestricted `Command::new(exe)` process).
//! - Enforces Windows Job Object limits:
//!   * `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (zero orphan processes on exit/drop),
//!   * hard per-process & job commit memory ceiling + IOCP OOM notification,
//!   * `ActiveProcessLimit` (default: 1, blocking child process spawning),
//!   * `JobObjectBasicUIRestrictions` (blocks clipboard, desktop, window handles),
//!   * `CREATE_NO_WINDOW`.
//! - Installs a CPython PEP 578 `sys.addaudithook` in the bootstrap shim as
//!   defense-in-depth, blocking `socket.*`, `subprocess.*`, `os.system`,
//!   `os.popen`, `os.spawn*`, `webbrowser.*`, and `open` outside Python stdlib /
//!   `isolated_dir`. `ctypes.*` and `winreg.*` are blocked for user code only, since
//!   numpy, pandas and openpyxl need them while importing.
//! - Runs all CELLAN workbook/file/export host calls over framed JSON-lines stdio
//!   into the parent's [`WorkbookBridge`] and create-only `fs_guard`, so every
//!   workbook write still lands as an atomic [`StagedWorkbookPatch`].

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};

use crate::ai_sandbox::fs_guard::{OutputDirSpec, ReadOnlyMounts};
use crate::ai_sandbox::host_ops::WorkbookBridge;
use crate::ai_sandbox::protocol::{
    DEFAULT_IDLE_TIMEOUT_MS, HostExcType, HostRequest, HostResponse, MAX_IPC_LINE_BYTES,
    SandboxProgress,
};
use crate::ai_sandbox::SandboxHost;

use super::sandbox_backend::{
    GuardedSandboxHost, InternalizedSliceRunner, SliceAttemptOutcome, box_staged_patch,
    bridge_from_snapshot, build_sandbox_limits, exported_records_from_created,
    is_image_limit_error, link_sandbox_cancel, mount_specs_from_attachments,
    sanitize_json_with_mounts, workbook_from_snapshot,
};
use super::traits::{
    CancelToken, CodeExecOutcome, CodeExecRequest, CodeExecutionBackend, SandboxBackendKind,
    SandboxProgressEvent, SandboxSnapshot, SliceMode, WorkbookHostPort,
};

const OS_PY_FRAME_PREFIX: &str = "\x1eCELLAN_OSPY1 ";
const OS_PY_MAX_CODE_BYTES: usize = 2 * 1024 * 1024;
const OS_PY_MAX_STDOUT_BYTES: usize = 64 * 1024;
const OS_PY_MAX_STDERR_CAPTURE_BYTES: usize = 16 * 1024;
const OS_PY_WATCHDOG_POLL_INTERVAL: Duration = Duration::from_millis(20);
const OS_PY_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const OS_PY_MIN_PYTHON_MINOR: u32 = 8;

/// Error prefix emitted when Windows AppContainer sandbox initialization fails
/// so `CompositeCodeBackend` can decide whether to fall back to `Monty`
/// (ONLY when `fallback_to_monty == true`) while `OsPythonBackend` itself
/// ALWAYS fails closed and never spawns an unrestricted process.
pub(super) const APP_CONTAINER_UNAVAILABLE_PREFIX: &str = "Windows AppContainer 沙箱不可用：";

/// Returns `true` when `err` came from AppContainer sandbox setup failure
/// prior to executing any user Python code.
#[must_use]
pub(super) fn is_app_container_unavailable_error(err: &str) -> bool {
    err.starts_with(APP_CONTAINER_UNAVAILABLE_PREFIX)
}

#[cfg(windows)]
const APP_CONTAINER_PROFILE_NAME: &str = "CELLAN.OsPythonSandbox.v1";
#[cfg(windows)]
const APP_CONTAINER_DISPLAY_NAME: &str = "CELLAN OS Python Sandbox";
#[cfg(windows)]
const APP_CONTAINER_DESCRIPTION: &str =
    "Zero-capability AppContainer sandbox for CELLAN local Python execution";

const KILL_NONE: u8 = 0;
const KILL_CANCELLED: u8 = 1;
const KILL_WALL_TIMEOUT: u8 = 2;
const KILL_IDLE_TIMEOUT: u8 = 3;
const KILL_OOM: u8 = 4;

static ISOLATED_DIR_SEQ: AtomicU64 = AtomicU64::new(1);

const PYTHON_LOADER_ONE_LINER: &str =
    "import sys,json; exec(compile(json.loads(sys.stdin.readline()), '<cellan_shim>', 'exec'))";

/// Self-contained Python bootstrap shim streamed over stdin line 0.
///
/// Saves real IPC pipes (`_ipc_in`, `_ipc_out`), redirects user `sys.stdout` to
/// a bounded buffer and `sys.stdin` to empty, registers all CELLAN host bridge
/// callables, executes user code with trailing-expression value capture, and
/// replies over framed JSON-lines.
const PYTHON_BOOTSTRAP_SHIM: &str = r#"
import ast
import datetime
import decimal
import io
import json
import os
import sys
import traceback

_PREFIX = "\x1eCELLAN_OSPY1 "
_ipc_in = sys.stdin
_ipc_out = sys.stdout
_MAX_JSON_DEPTH = 32

class _BoundedOut(io.StringIO):
    def __init__(self, limit):
        super().__init__()
        self._limit = max(1024, int(limit))
        self._written = 0
        self._truncated = False

    def write(self, s):
        if not isinstance(s, str):
            s = str(s)
        if self._truncated:
            return len(s)
        rem = self._limit - self._written
        if len(s) <= rem:
            self._written += len(s)
            return super().write(s)
        if rem > 0:
            super().write(s[:rem])
            self._written += rem
        super().write("\n... [stdout truncated]")
        self._truncated = True
        return len(s)

def _finite(value, strict):
    if value == value and value not in (float("inf"), float("-inf")):
        return value
    if strict:
        raise ValueError(
            "non-finite number (NaN/Infinity) cannot be written to the workbook; "
            "pass None to clear a cell, or text such as '#N/A'"
        )
    return None

def _json_safe(obj, depth=0, strict=False):
    if depth > _MAX_JSON_DEPTH:
        return "<max depth>"
    if obj is None or isinstance(obj, (bool, int)):
        return obj
    if isinstance(obj, float):
        return _finite(obj, strict)
    if isinstance(obj, str):
        return obj
    if isinstance(obj, decimal.Decimal):
        return _finite(float("nan") if obj.is_nan() else float(obj), strict)
    if isinstance(obj, (datetime.datetime, datetime.date, datetime.time)):
        return obj.isoformat()
    if isinstance(obj, bytes):
        return f"<bytes len={len(obj)}>"
    if isinstance(obj, (list, tuple, set, frozenset)):
        return [_json_safe(x, depth + 1, strict) for x in obj]
    if isinstance(obj, dict):
        return {str(k): _json_safe(v, depth + 1, strict) for k, v in obj.items()}
    if strict and hasattr(obj, "__float__"):
        try:
            value = float(obj)
        except (TypeError, ValueError, OverflowError):
            value = 0.0
        _finite(value, strict)
    return str(obj)

def _send(msg):
    line = _PREFIX + json.dumps(msg, ensure_ascii=False, separators=(",", ":")) + "\n"
    _ipc_out.write(line)
    _ipc_out.flush()

def _recv():
    while True:
        raw = _ipc_in.readline()
        if not raw:
            return None
        if raw.startswith(_PREFIX):
            return json.loads(raw[len(_PREFIX):])

_EXC_MAP = {
    "ValueError": ValueError,
    "TypeError": TypeError,
    "PermissionError": PermissionError,
    "FileNotFoundError": FileNotFoundError,
    "FileExistsError": FileExistsError,
    "RuntimeError": RuntimeError,
    "IndexError": IndexError,
    "KeyError": KeyError,
    "OSError": OSError,
    "NameError": NameError,
}

_next_call_id = 0

class _RangeDict(dict):
    __slots__ = ("_sparse_formulas", "_formulas_loaded")

    def __init__(self, base, sparse_formulas):
        super().__init__(base)
        self._sparse_formulas = sparse_formulas
        self._formulas_loaded = False

    def _ensure_formulas(self):
        if not self._formulas_loaded:
            rows = int(super().get("rows", 0))
            cols = int(super().get("cols", 0))
            grid = [[None] * cols for _ in range(rows)]
            for item in self._sparse_formulas:
                r, c, formula = item[0], item[1], item[2]
                if 0 <= r < rows and 0 <= c < cols:
                    grid[r][c] = formula
            super().__setitem__("formulas", grid)
            self._sparse_formulas = None
            self._formulas_loaded = True

    def __getitem__(self, key):
        if key == "formulas" and not self._formulas_loaded:
            self._ensure_formulas()
        return super().__getitem__(key)

    def get(self, key, default=None):
        if key == "formulas" and not self._formulas_loaded:
            self._ensure_formulas()
        return super().get(key, default)

    def __contains__(self, key):
        if key == "formulas" and not self._formulas_loaded:
            return True
        return super().__contains__(key)

    def __len__(self):
        return super().__len__() + (0 if self._formulas_loaded else 1)

    def __iter__(self):
        self._ensure_formulas()
        return super().__iter__()

    def keys(self):
        self._ensure_formulas()
        return super().keys()

    def values(self):
        self._ensure_formulas()
        return super().values()

    def items(self):
        self._ensure_formulas()
        return super().items()

    def pop(self, key, *args):
        if key == "formulas" and not self._formulas_loaded:
            self._ensure_formulas()
        return super().pop(key, *args)

    def setdefault(self, key, default=None):
        if key == "formulas" and not self._formulas_loaded:
            self._ensure_formulas()
        return super().setdefault(key, default)

    def copy(self):
        self._ensure_formulas()
        return dict(self)

    def __eq__(self, other):
        self._ensure_formulas()
        return super().__eq__(other)

    def __repr__(self):
        self._ensure_formulas()
        return super().__repr__()

def _ipc_host_call(name, args, kwargs):
    global _next_call_id
    # None means "clear" to the workbook functions, so NaN must not turn into it.
    strict = name.startswith("wb_")
    args = _json_safe(list(args), 0, strict)
    kwargs = _json_safe(dict(kwargs), 0, strict)
    _next_call_id += 1
    cid = _next_call_id
    _send({
        "type": "host_call",
        "id": cid,
        "name": name,
        "args": args,
        "kwargs": kwargs,
    })
    reply = _recv()
    if reply is None:
        raise RuntimeError("CELLAN host IPC closed")
    if reply.get("type") != "host_reply" or reply.get("id") != cid:
        raise RuntimeError("CELLAN host IPC protocol mismatch")
    if reply.get("status") == "ok":
        val = reply.get("value")
        if isinstance(val, dict) and "__cellan_sparse_formulas__" in val:
            sparse = val.pop("__cellan_sparse_formulas__")
            return _RangeDict(val, sparse)
        return val
    exc_cls = _EXC_MAP.get(reply.get("exc_type", "RuntimeError"), RuntimeError)
    raise exc_cls(reply.get("message", "host call failed"))

def _make_host_fn(fn_name):
    def _fn(*args, **kwargs):
        return _ipc_host_call(fn_name, args, kwargs)
    _fn.__name__ = fn_name
    return _fn

def _install_audit_hook():
    _normcase = os.path.normcase
    _realpath = os.path.realpath
    _abspath = os.path.abspath
    _fspath = os.fspath
    _sep = os.sep
    _isdir = os.path.isdir
    _dirname = os.path.dirname
    _basename = os.path.basename
    _o_wronly = getattr(os, "O_WRONLY", 1)
    _o_rdwr = getattr(os, "O_RDWR", 2)
    _o_creat = getattr(os, "O_CREAT", 0x0100)
    _o_trunc = getattr(os, "O_TRUNC", 0x0200)
    _o_append = getattr(os, "O_APPEND", 0x0008)
    _write_flag_mask = _o_wronly | _o_rdwr | _o_creat | _o_trunc | _o_append

    def _canon(p):
        if isinstance(p, bytes):
            p = os.fsdecode(p)
        else:
            p = _fspath(p)
            if isinstance(p, bytes):
                p = os.fsdecode(p)
        return _normcase(_realpath(_abspath(p)))

    _isolated_dir = _canon(os.getcwd())
    _read_roots = []
    for _cand in (
        getattr(sys, "prefix", None),
        getattr(sys, "base_prefix", None),
        getattr(sys, "exec_prefix", None),
        getattr(sys, "base_exec_prefix", None),
        *list(sys.path),
    ):
        if not _cand or _cand in (".", ""):
            continue
        try:
            _rc = _canon(_cand)
        except Exception:
            continue
        if _rc and _rc not in _read_roots and _isdir(_rc):
            _read_roots.append(_rc)
    _read_roots_tuple = tuple(_read_roots)

    def _within(target, root):
        if target == root:
            return True
        prefix = root if root.endswith(_sep) else (root + _sep)
        return target.startswith(prefix)

    def _is_write_open(mode, flags):
        if isinstance(mode, str):
            for ch in ("w", "a", "x", "+"):
                if ch in mode:
                    return True
        if isinstance(flags, int) and (flags & _write_flag_mask) != 0:
            return True
        return False

    _DENY_PREFIXES = (
        "socket.",
        "subprocess.",
        "os.spawn",
        "webbrowser.",
        "http.client.",
        "ftplib.",
        "smtplib.",
        "poplib.",
        "imaplib.",
        "nntplib.",
        "telnetlib.",
    )
    _DENY_EXACT = frozenset((
        "os.system",
        "os.popen",
        "os.posix_spawn",
        "os.fork",
        "os.forkpty",
        "os.exec",
        "os.kill",
        "os.startfile",
        "urllib.Request",
        "_winapi.CreateProcess",
        "msvcrt.open_osfhandle",
        "msvcrt.get_osfhandle",
    ))
    _MUTATING_FS_EVENTS = frozenset((
        "os.remove",
        "os.unlink",
        "os.rmdir",
        "os.mkdir",
        "os.rename",
        "os.replace",
        "os.chmod",
        "os.truncate",
        "os.symlink",
        "os.link",
        "shutil.rmtree",
        "shutil.copyfile",
        "shutil.copymode",
        "shutil.copystat",
        "shutil.move",
        "shutil.chown",
    ))
    _LIST_FS_EVENTS = frozenset((
        "os.listdir",
        "os.scandir",
        "glob.glob",
        "pathlib.Path.glob",
        "pathlib.Path.rglob",
    ))

    # Installed packages (numpy, pandas, openpyxl) load DLLs and read the registry while
    # importing, so these events are refused only when user code triggers them. The
    # zero-capability AppContainer stays the real boundary for what those calls can reach.
    _LIBRARY_ONLY_PREFIXES = ("ctypes.", "winreg.")
    _getframe = sys._getframe
    _library_files = {}

    def _is_library_file(filename):
        known = _library_files.get(filename)
        if known is None:
            if filename.startswith("<frozen "):
                known = True
            else:
                try:
                    target = _canon(filename)
                    known = any(_within(target, root) for root in _read_roots_tuple)
                except Exception:
                    known = False
            _library_files[filename] = known
        return known

    def _called_from_library():
        # Skip the ctypes package itself: `ctypes.WinDLL(...)` in user code raises the
        # event from inside ctypes, one or more frames above the real caller.
        frame = _getframe(2)
        while frame is not None:
            name = frame.f_code.co_filename
            if _basename(_dirname(name)).lower() != "ctypes":
                return _is_library_file(name)
            frame = frame.f_back
        return False

    def _cellan_audit_hook(event, args):
        if event.startswith(_LIBRARY_ONLY_PREFIXES) and not _called_from_library():
            raise PermissionError(f"CELLAN sandbox blocked '{event}'")
        if event in _DENY_EXACT:
            raise PermissionError(f"CELLAN sandbox blocked '{event}'")
        for _pfx in _DENY_PREFIXES:
            if event.startswith(_pfx):
                raise PermissionError(f"CELLAN sandbox blocked '{event}'")
        if event == "open":
            if not args:
                raise PermissionError("CELLAN sandbox blocked open()")
            _path_arg = args[0]
            _mode = args[1] if len(args) > 1 else None
            _flags = args[2] if len(args) > 2 else None
            if isinstance(_path_arg, int):
                raise PermissionError("CELLAN sandbox blocked raw file descriptor open()")
            try:
                _target = _canon(_path_arg)
            except Exception:
                raise PermissionError("CELLAN sandbox blocked unresolved path open()")
            if _within(_target, _isolated_dir):
                return
            if not _is_write_open(_mode, _flags):
                for _root in _read_roots_tuple:
                    if _within(_target, _root):
                        return
            raise PermissionError("CELLAN sandbox blocked file access outside isolated directory")
        if event in _MUTATING_FS_EVENTS:
            if not args:
                raise PermissionError(f"CELLAN sandbox blocked '{event}'")
            for _p in args:
                if _p is None or isinstance(_p, (int, bool)):
                    continue
                if isinstance(_p, (str, bytes)) or hasattr(_p, "__fspath__"):
                    try:
                        _target = _canon(_p)
                    except Exception:
                        raise PermissionError(f"CELLAN sandbox blocked '{event}'")
                    if not _within(_target, _isolated_dir):
                        raise PermissionError(f"CELLAN sandbox blocked '{event}' outside isolated directory")
            return
        if event in _LIST_FS_EVENTS:
            _p = args[0] if args else "."
            if _p is None:
                _p = "."
            if isinstance(_p, int):
                raise PermissionError(f"CELLAN sandbox blocked '{event}' on file descriptor")
            try:
                _target = _canon(_p)
            except Exception:
                raise PermissionError(f"CELLAN sandbox blocked '{event}'")
            if _within(_target, _isolated_dir):
                return
            for _root in _read_roots_tuple:
                if _within(_target, _root):
                    return
            raise PermissionError(f"CELLAN sandbox blocked '{event}' outside isolated directory")

    sys.addaudithook(_cellan_audit_hook)

def _run():
    _send({
        "type": "ready",
        "pid": os.getpid(),
        "python_version": f"{sys.version_info.major}.{sys.version_info.minor}.{sys.version_info.micro}",
    })
    req = _recv()
    if req is None or req.get("type") != "exec":
        return
    code = req.get("code", "")
    host_fns = req.get("host_functions", [])
    max_stdout = req.get("max_stdout_bytes", 65536)

    out_buf = _BoundedOut(max_stdout)
    sys.stdout = out_buf
    sys.stdin = io.StringIO("")

    ns = {"__name__": "__main__", "__builtins__": __builtins__}
    for fn_name in host_fns:
        ns[fn_name] = _make_host_fn(fn_name)

    # Strip any OS-injected AppContainer profile environment variables before
    # installing the audit hook and running user code.
    for _env_k in list(os.environ.keys()):
        if _env_k.upper() in (
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "HOME",
            "HOMEDRIVE",
            "HOMEPATH",
        ):
            os.environ.pop(_env_k, None)

    _install_audit_hook()

    try:
        tree = ast.parse(code, "<cellan_script>", "exec")
        last_expr = None
        if tree.body and isinstance(tree.body[-1], ast.Expr):
            last_expr = ast.Expression(body=tree.body.pop().value)
            ast.fix_missing_locations(last_expr)
        if tree.body:
            exec(compile(tree, "<cellan_script>", "exec"), ns, ns)
        val = eval(compile(last_expr, "<cellan_script>", "eval"), ns, ns) if last_expr is not None else None
        _send({
            "type": "finished",
            "ok": True,
            "value": _json_safe(val),
            "stdout": out_buf.getvalue(),
            "error": None,
            "error_type": None,
        })
    except MemoryError as exc:
        _send({
            "type": "finished",
            "ok": False,
            "value": None,
            "stdout": out_buf.getvalue(),
            "error": f"MemoryError: {exc}",
            "error_type": "MemoryError",
        })
    except BaseException as exc:
        tb = traceback.format_exc(limit=8)
        _send({
            "type": "finished",
            "ok": False,
            "value": None,
            "stdout": out_buf.getvalue(),
            "error": f"{type(exc).__name__}: {exc}\n{tb}".strip(),
            "error_type": type(exc).__name__,
        })

_run()
"#;

// ============================================================================
// Public Configuration & Runtime Discovery
// ============================================================================

/// Configuration for [`OsPythonBackend`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsPythonConfig {
    /// Explicit `python.exe` path; when `None`, probes `PATH` / standard Windows installs.
    pub python_exe: Option<PathBuf>,
    /// Hard OS Job Object process commit limit in bytes (default: 512 MiB).
    pub max_memory_bytes: usize,
    /// Hard wall-clock timeout in milliseconds (default: 120s).
    pub wall_timeout_ms: u64,
    /// Maximum child processes allowed inside the Job Object (default: 1, blocking child spawns).
    pub max_active_processes: u32,
}

impl Default for OsPythonConfig {
    fn default() -> Self {
        Self {
            python_exe: None,
            max_memory_bytes: 512 * 1024 * 1024,
            wall_timeout_ms: 120_000,
            max_active_processes: 1,
        }
    }
}

/// Verified local Python 3 runtime discovered by [`detect_python_runtime`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedPythonRuntime {
    pub executable: PathBuf,
    pub version: String,
    pub source: String,
}

/// Diagnostic details describing which OS-level isolation primitives applied.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IsolationDiagnostics {
    pub job_object_applied: bool,
    pub ui_restrictions_applied: bool,
    pub app_container_applied: bool,
    pub restricted_token_applied: bool,
    pub restricted_token_fallback_reason: Option<String>,
    pub audit_hook_installed: bool,
    pub memory_limit_bytes: usize,
    pub active_process_limit: u32,
    pub isolated_cwd_used: bool,
    pub scrubbed_env_count: usize,
}

/// Returns `true` when `key` represents a sensitive credential, proxy, or host
/// profile variable that must NEVER be passed into an isolated Python child.
#[must_use]
pub fn is_sensitive_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    const SENSITIVE_SUBSTRINGS: &[&str] = &[
        "API_KEY",
        "APIKEY",
        "TOKEN",
        "SECRET",
        "PASSWORD",
        "PASSWD",
        "CREDENTIAL",
        "PRIVATE_KEY",
        "AUTH",
        "BEARER",
        "PROXY",
        "COOKIE",
        "SESSION",
        "ACCESS_KEY",
    ];
    if SENSITIVE_SUBSTRINGS.iter().any(|pat| upper.contains(pat)) {
        return true;
    }
    const SENSITIVE_EXACT_OR_PREFIX: &[&str] = &[
        "USERPROFILE",
        "HOME",
        "HOMEDRIVE",
        "HOMEPATH",
        "APPDATA",
        "LOCALAPPDATA",
        "USERNAME",
        "USERDOMAIN",
        "COMPUTERNAME",
        "OPENAI_",
        "DEEPSEEK_",
        "ANTHROPIC_",
        "GEMINI_",
        "AZURE_",
        "AWS_",
        "GCP_",
        "GOOGLE_",
        "GITHUB_",
        "GITLAB_",
        "CELLAN_",
    ];
    SENSITIVE_EXACT_OR_PREFIX
        .iter()
        .any(|pat| upper == *pat || (pat.ends_with('_') && upper.starts_with(pat)))
}

/// Builds a strictly allowlisted, scrubbed environment map for the child Python
/// process, ensuring zero sensitive variables leak from the host environment.
#[must_use]
pub fn build_scrubbed_env(
    parent_env: &[(String, String)],
    isolated_temp_dir: &Path,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    const ALLOWED_OS_KEYS: &[&str] = &[
        "SYSTEMROOT",
        "WINDIR",
        "NUMBER_OF_PROCESSORS",
        "PROCESSOR_ARCHITECTURE",
    ];
    for (k, v) in parent_env {
        if is_sensitive_env_key(k) {
            continue;
        }
        let upper = k.to_ascii_uppercase();
        if ALLOWED_OS_KEYS.contains(&upper.as_str()) {
            out.insert(upper, v.clone());
        }
    }
    let temp_str = isolated_temp_dir.to_string_lossy().into_owned();
    out.insert("TEMP".to_owned(), temp_str.clone());
    out.insert("TMP".to_owned(), temp_str);
    out.insert("PYTHONNOUSERSITE".to_owned(), "1".to_owned());
    out.insert("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned());
    out.insert("PYTHONUTF8".to_owned(), "1".to_owned());
    out.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());
    out.insert("PYTHONHASHSEED".to_owned(), "0".to_owned());
    out
}

fn current_parent_env() -> Vec<(String, String)> {
    std::env::vars().collect()
}

fn is_windows_store_alias(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    lower.contains("\\windowsapps\\") || lower.contains("/windowsapps/")
}

/// Probes `exe` to verify it is a working Python 3.8+ interpreter.
fn probe_python_version(exe: &Path) -> Option<String> {
    if !exe.is_file() || is_windows_store_alias(exe) {
        return None;
    }
    let isolated_dir = IsolatedRunDir::create("probe").ok()?;
    let env = build_scrubbed_env(&current_parent_env(), isolated_dir.path());
    let mut cmd = Command::new(exe);
    cmd.args([
        "-I",
        "-c",
        "import sys; v=sys.version_info; print(f'{v.major}.{v.minor}.{v.micro}')",
    ])
    .current_dir(isolated_dir.path())
    .env_clear()
    .envs(&env)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + OS_PY_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_string(&mut stdout);
                }
                let ver = stdout.trim();
                let mut parts = ver.split('.');
                let major: u32 = parts.next()?.parse().ok()?;
                let minor: u32 = parts.next()?.parse().ok()?;
                if major == 3 && minor >= OS_PY_MIN_PYTHON_MINOR {
                    return Some(ver.to_owned());
                }
                return None;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Auto-detects or validates a local/intranet Python 3.8+ executable.
///
/// Skips Microsoft Store `WindowsApps` app execution aliases and verifies
/// version >= 3.8 using an isolated probe subprocess.
#[must_use]
pub fn detect_python_runtime(explicit: Option<&Path>) -> Option<DetectedPythonRuntime> {
    if let Some(path) = explicit {
        let version = probe_python_version(path)?;
        return Some(DetectedPythonRuntime {
            executable: path.to_path_buf(),
            version,
            source: "explicit".to_owned(),
        });
    }

    // 1. Probe PATH entries (skipping WindowsApps store stub).
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            for bin in ["python.exe", "python3.exe", "python3", "python"] {
                let candidate = dir.join(bin);
                if let Some(version) = probe_python_version(&candidate) {
                    return Some(DetectedPythonRuntime {
                        executable: candidate,
                        version,
                        source: "PATH".to_owned(),
                    });
                }
            }
        }
    }

    // 2. Probe standard Windows Python 3 installation folders (newest first).
    let mut standard_roots: Vec<PathBuf> = Vec::new();
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        standard_roots.push(PathBuf::from(local_app_data).join("Programs").join("Python"));
    }
    standard_roots.push(PathBuf::from(r"C:\Program Files"));
    standard_roots.push(PathBuf::from(r"C:\"));

    let mut candidates: Vec<PathBuf> = Vec::new();
    for root in standard_roots {
        let Ok(rd) = fs::read_dir(&root) else {
            continue;
        };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let lower = name.to_string_lossy().to_ascii_lowercase();
            if lower.starts_with("python3") {
                let exe = entry.path().join("python.exe");
                if exe.is_file() {
                    candidates.push(exe);
                }
            }
        }
    }
    candidates.sort();
    candidates.reverse();
    for candidate in candidates {
        if let Some(version) = probe_python_version(&candidate) {
            return Some(DetectedPythonRuntime {
                executable: candidate,
                version,
                source: "standard_install".to_owned(),
            });
        }
    }

    // 3. Last resort: Windows Python Launcher (`py.exe -3`).
    #[cfg(windows)]
    {
        let py_launcher = Path::new(r"C:\Windows\py.exe");
        if py_launcher.is_file() {
            let mut cmd = Command::new(py_launcher);
            cmd.args(["-3", "-c", "import sys; print(sys.executable)"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            {
                use std::os::windows::process::CommandExt;
                use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
                cmd.creation_flags(CREATE_NO_WINDOW);
            }
            if let Some(exe_str) = run_probe_command_with_timeout(cmd, OS_PY_PROBE_TIMEOUT) {
                let exe_str = exe_str.trim().to_owned();
                if !exe_str.is_empty() {
                    let exe = PathBuf::from(exe_str);
                    if let Some(version) = probe_python_version(&exe) {
                        return Some(DetectedPythonRuntime {
                            executable: exe,
                            version,
                            source: "py_launcher".to_owned(),
                        });
                    }
                }
            }
        }
    }

    None
}

#[cfg(windows)]
fn run_probe_command_with_timeout(mut cmd: Command, timeout: Duration) -> Option<String> {
    let mut child = cmd.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut stdout = String::new();
                if let Some(mut pipe) = child.stdout.take() {
                    let _ = pipe.read_to_string(&mut stdout);
                }
                return Some(stdout);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(15));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

// ============================================================================
// Isolated Per-Run Temporary Directory (RAII)
// ============================================================================

struct IsolatedRunDir {
    path: PathBuf,
}

impl IsolatedRunDir {
    fn create(tag: &str) -> Result<Self, String> {
        let seq = ISOLATED_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cellan-ospy-{}-{}-{}",
            std::process::id(),
            seq,
            tag
        ));
        fs::create_dir_all(&dir).map_err(|e| format!("无法创建隔离运行目录：{e}"))?;
        Ok(Self { path: dir })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for IsolatedRunDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

// ============================================================================
// Framed Stdio IPC Protocol (Generic over Read/Write for full unit-testability)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OsPyParentMsg {
    Exec {
        code: String,
        host_functions: Vec<String>,
        max_stdout_bytes: usize,
    },
    HostReply {
        id: u64,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<JsonValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exc_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OsPyWorkerMsg {
    Ready {
        pid: u32,
        #[serde(default)]
        python_version: String,
    },
    HostCall {
        id: u64,
        name: String,
        #[serde(default)]
        args: Vec<JsonValue>,
        #[serde(default)]
        kwargs: BTreeMap<String, JsonValue>,
    },
    Finished {
        ok: bool,
        #[serde(default)]
        value: JsonValue,
        #[serde(default)]
        stdout: String,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        error_type: Option<String>,
    },
}

fn write_ospy_frame<W: Write, T: Serialize>(writer: &mut W, msg: &T) -> io::Result<()> {
    let payload = serde_json::to_vec(msg).map_err(|e| {
        io::Error::new(io::ErrorKind::InvalidInput, format!("IPC encode failed: {e}"))
    })?;
    if OS_PY_FRAME_PREFIX.len() + payload.len() + 1 > MAX_IPC_LINE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("IPC frame too large (> {MAX_IPC_LINE_BYTES} bytes)"),
        ));
    }
    writer.write_all(OS_PY_FRAME_PREFIX.as_bytes())?;
    writer.write_all(&payload)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn read_ospy_frame<R: BufRead>(reader: &mut R) -> io::Result<Option<OsPyWorkerMsg>> {
    loop {
        let mut line = Vec::new();
        loop {
            let available = reader.fill_buf()?;
            if available.is_empty() {
                if line.is_empty() {
                    return Ok(None);
                }
                break;
            }
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                let take = pos + 1;
                if line.len().saturating_add(take) > MAX_IPC_LINE_BYTES {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("IPC line exceeded {MAX_IPC_LINE_BYTES} bytes"),
                    ));
                }
                line.extend_from_slice(&available[..take]);
                reader.consume(take);
                break;
            }
            let n = available.len();
            if line.len().saturating_add(n) > MAX_IPC_LINE_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("IPC line exceeded {MAX_IPC_LINE_BYTES} bytes"),
                ));
            }
            line.extend_from_slice(available);
            reader.consume(n);
        }

        let text = String::from_utf8(line)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("UTF-8 error: {e}")))?;
        let trimmed = text.trim_end_matches(['\r', '\n']);
        if let Some(json_part) = trimmed.strip_prefix(OS_PY_FRAME_PREFIX) {
            let msg: OsPyWorkerMsg = serde_json::from_str(json_part).map_err(|e| {
                io::Error::new(io::ErrorKind::InvalidData, format!("IPC decode failed: {e}"))
            })?;
            return Ok(Some(msg));
        }
        // Ignore stray non-protocol lines before framed messages.
    }
}

fn exc_type_name(exc: HostExcType) -> &'static str {
    match exc {
        HostExcType::ValueError => "ValueError",
        HostExcType::TypeError => "TypeError",
        HostExcType::PermissionError => "PermissionError",
        HostExcType::FileNotFoundError => "FileNotFoundError",
        HostExcType::FileExistsError => "FileExistsError",
        HostExcType::RuntimeError => "RuntimeError",
        HostExcType::IndexError => "IndexError",
        HostExcType::KeyError => "KeyError",
        HostExcType::OSError => "OSError",
        HostExcType::NameError => "NameError",
    }
}

struct ProtocolRunOutcome {
    ok: bool,
    value: JsonValue,
    stdout: String,
    error: Option<String>,
    error_type: Option<String>,
    host_elapsed_ms: u64,
    python_version: String,
}

fn run_os_python_protocol<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    code: &str,
    host: &mut dyn SandboxHost,
    mounts: &ReadOnlyMounts,
    progress: &SandboxProgress,
    cancel: &CancelToken,
    wall_timeout: Duration,
    idle_timeout_ms: u64,
    started: Instant,
) -> Result<ProtocolRunOutcome, io::Error> {
    let mut host_elapsed = Duration::ZERO;
    let python_version = match read_ospy_frame(reader)? {
        Some(OsPyWorkerMsg::Ready { python_version, .. }) => {
            progress.touch_activity();
            python_version
        }
        Some(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected Ready handshake from OS Python worker",
            ));
        }
        None => {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "OS Python worker exited before Ready",
            ));
        }
    };

    write_ospy_frame(
        writer,
        &OsPyParentMsg::Exec {
            code: code.to_owned(),
            host_functions: host.exported_functions(),
            max_stdout_bytes: OS_PY_MAX_STDOUT_BYTES,
        },
    )?;

    loop {
        if cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        if started.elapsed() >= wall_timeout {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "wall timeout"));
        }
        if idle_timeout_ms > 0 && progress.idle_elapsed_ms() >= idle_timeout_ms {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "idle timeout"));
        }

        let Some(msg) = read_ospy_frame(reader)? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "OS Python worker exited before sending Finished",
            ));
        };

        match msg {
            OsPyWorkerMsg::HostCall {
                id,
                name,
                args,
                kwargs,
            } => {
                progress.inc_host_calls();
                let call_started = Instant::now();
                let resp = host.handle_call(HostRequest { name, args, kwargs });
                host_elapsed += call_started.elapsed();
                progress.touch_activity();

                let reply = match resp {
                    HostResponse::Ok { mut value } => {
                        sanitize_json_with_mounts(&mut value, mounts);
                        OsPyParentMsg::HostReply {
                            id,
                            status: "ok".to_owned(),
                            value: Some(value),
                            exc_type: None,
                            message: None,
                        }
                    }
                    HostResponse::RangeData(data) => {
                        let mut value = data.into_compact_wire_json();
                        sanitize_json_with_mounts(&mut value, mounts);
                        OsPyParentMsg::HostReply {
                            id,
                            status: "ok".to_owned(),
                            value: Some(value),
                            exc_type: None,
                            message: None,
                        }
                    }
                    HostResponse::Err { exc_type, message } => OsPyParentMsg::HostReply {
                        id,
                        status: "err".to_owned(),
                        value: None,
                        exc_type: Some(exc_type_name(exc_type).to_owned()),
                        message: Some(mounts.sanitize_error(&message)),
                    },
                };

                if let Err(e) = write_ospy_frame(writer, &reply) {
                    if e.kind() == io::ErrorKind::InvalidInput {
                        write_ospy_frame(
                            writer,
                            &OsPyParentMsg::HostReply {
                                id,
                                status: "err".to_owned(),
                                value: None,
                                exc_type: Some("ValueError".to_owned()),
                                message: Some(format!(
                                    "host call reply exceeded IPC frame limit ({e})"
                                )),
                            },
                        )?;
                    } else {
                        return Err(e);
                    }
                }
            }
            OsPyWorkerMsg::Finished {
                ok,
                mut value,
                stdout,
                error,
                error_type,
            } => {
                progress.touch_activity();
                sanitize_json_with_mounts(&mut value, mounts);
                let sanitized_stdout = mounts.sanitize_error(&stdout);
                let sanitized_error = error.map(|e| mounts.sanitize_error(&e));
                return Ok(ProtocolRunOutcome {
                    ok,
                    value,
                    stdout: sanitized_stdout,
                    error: sanitized_error,
                    error_type,
                    host_elapsed_ms: u64::try_from(host_elapsed.as_millis()).unwrap_or(u64::MAX),
                    python_version,
                });
            }
            OsPyWorkerMsg::Ready { .. } => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected duplicate Ready frame",
                ));
            }
        }
    }
}

// ============================================================================
// Windows OS-Level Isolation (Job Object + UI Restrictions + Restricted Token)
// ============================================================================

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobWaitOutcome {
    MemoryLimitExceeded,
    Stopped,
    Timeout,
    Other,
}

#[cfg(windows)]
const OSPY_JOB_KEY: usize = 0x4F53_5059;
#[cfg(windows)]
const OSPY_STOP_KEY: usize = 0x4F53_5354;

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreatePipe(
        hreadpipe: *mut windows_sys::Win32::Foundation::HANDLE,
        hwritepipe: *mut windows_sys::Win32::Foundation::HANDLE,
        lppipeattributes: *const windows_sys::Win32::Security::SECURITY_ATTRIBUTES,
        nsize: u32,
    ) -> i32;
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
struct OsPythonJobGuard {
    job_handle: Mutex<usize>,
    iocp_handle: usize,
    oom_violated: AtomicBool,
    ui_restrictions_applied: bool,
}

#[cfg(windows)]
impl OsPythonJobGuard {
    fn create(max_memory_bytes: usize, max_active_processes: u32) -> Result<Self, String> {
        use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION, JOB_OBJECT_LIMIT_JOB_MEMORY,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_PROCESS_MEMORY,
            JOB_OBJECT_UILIMIT_DESKTOP, JOB_OBJECT_UILIMIT_DISPLAYSETTINGS,
            JOB_OBJECT_UILIMIT_EXITWINDOWS, JOB_OBJECT_UILIMIT_GLOBALATOMS,
            JOB_OBJECT_UILIMIT_HANDLES, JOB_OBJECT_UILIMIT_READCLIPBOARD,
            JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS, JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
            JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_UI_RESTRICTIONS,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectAssociateCompletionPortInformation,
            JobObjectBasicUIRestrictions, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Anonymous Job Object creation with null security attributes & null name.
        let job: HANDLE = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            let err = unsafe { GetLastError() };
            return Err(format!("CreateJobObjectW failed (win32 error {err})"));
        }

        // SAFETY: Zero-initialized Win32 POD struct.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        let mut flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
            | JOB_OBJECT_LIMIT_DIE_ON_UNHANDLED_EXCEPTION
            | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        info.BasicLimitInformation.ActiveProcessLimit = max_active_processes.max(1);
        if max_memory_bytes > 0 {
            flags |= JOB_OBJECT_LIMIT_PROCESS_MEMORY | JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.ProcessMemoryLimit = max_memory_bytes;
            info.JobMemoryLimit = max_memory_bytes;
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

        // Apply UI restrictions so isolated Python cannot access clipboard, desktop, or UI handles.
        let ui_restrict = JOBOBJECT_BASIC_UI_RESTRICTIONS {
            UIRestrictionsClass: JOB_OBJECT_UILIMIT_DESKTOP
                | JOB_OBJECT_UILIMIT_DISPLAYSETTINGS
                | JOB_OBJECT_UILIMIT_EXITWINDOWS
                | JOB_OBJECT_UILIMIT_GLOBALATOMS
                | JOB_OBJECT_UILIMIT_HANDLES
                | JOB_OBJECT_UILIMIT_READCLIPBOARD
                | JOB_OBJECT_UILIMIT_SYSTEMPARAMETERS
                | JOB_OBJECT_UILIMIT_WRITECLIPBOARD,
        };
        let ui_restrictions_applied = unsafe {
            SetInformationJobObject(
                job,
                JobObjectBasicUIRestrictions,
                (&ui_restrict as *const JOBOBJECT_BASIC_UI_RESTRICTIONS).cast(),
                std::mem::size_of::<JOBOBJECT_BASIC_UI_RESTRICTIONS>() as u32,
            ) != 0
        };

        let iocp: HANDLE =
            unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1) };
        if !iocp.is_null() {
            let assoc = JOBOBJECT_ASSOCIATE_COMPLETION_PORT {
                CompletionKey: OSPY_JOB_KEY as *mut std::ffi::c_void,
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
                    "SetInformationJobObject(IOCP) failed (win32 error {err})"
                ));
            }
        }

        Ok(Self {
            job_handle: Mutex::new(job as usize),
            iocp_handle: iocp as usize,
            oom_violated: AtomicBool::new(false),
            ui_restrictions_applied,
        })
    }

    fn assign_raw_process(&self, proc_handle: windows_sys::Win32::Foundation::HANDLE) -> Result<(), String> {
        use windows_sys::Win32::Foundation::{GetLastError, HANDLE};
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;
        let guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == 0 {
            return Err("Job Object handle already closed".to_owned());
        }
        let ok = unsafe { AssignProcessToJobObject(*guard as HANDLE, proc_handle) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            return Err(format!("AssignProcessToJobObject failed (win32 error {err})"));
        }
        Ok(())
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
        if key == OSPY_STOP_KEY {
            return JobWaitOutcome::Stopped;
        }
        if key == OSPY_JOB_KEY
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
                JobWaitOutcome::Timeout | JobWaitOutcome::MemoryLimitExceeded => break,
                JobWaitOutcome::Stopped | JobWaitOutcome::Other => continue,
            }
        }
    }

    fn wake_watchdog(&self) {
        use windows_sys::Win32::Foundation::HANDLE;
        if self.iocp_handle != 0 {
            unsafe {
                let _ = PostQueuedCompletionStatus(
                    self.iocp_handle as HANDLE,
                    0,
                    OSPY_STOP_KEY,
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
impl Drop for OsPythonJobGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        let mut guard = self.job_handle.lock().unwrap_or_else(|e| e.into_inner());
        let raw_job = *guard;
        *guard = 0;
        drop(guard);
        if raw_job != 0 {
            unsafe {
                let _ = CloseHandle(raw_job as HANDLE);
            }
        }
        if self.iocp_handle != 0 {
            let raw_iocp = self.iocp_handle;
            self.iocp_handle = 0;
            unsafe {
                let _ = CloseHandle(raw_iocp as HANDLE);
            }
        }
    }
}

#[cfg(not(windows))]
struct OsPythonJobGuard {
    ui_restrictions_applied: bool,
}

#[cfg(not(windows))]
impl OsPythonJobGuard {
    fn create(_max_memory_bytes: usize, _max_active_processes: u32) -> Result<Self, String> {
        Ok(Self {
            ui_restrictions_applied: false,
        })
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
    fn terminate(&self) {}
    fn peak_memory_bytes(&self) -> Option<usize> {
        None
    }
}

/// Process handle for a Win32 AppContainer `CreateProcessW` child.
enum ManagedChild {
    #[cfg(windows)]
    Win32Handle {
        handle: usize,
        pid: u32,
    },
    #[cfg(not(windows))]
    Unsupported,
}

impl ManagedChild {
    fn pid(&self) -> u32 {
        match self {
            #[cfg(windows)]
            Self::Win32Handle { pid, .. } => *pid,
            #[cfg(not(windows))]
            Self::Unsupported => 0,
        }
    }

    fn kill_and_wait(&mut self, job: &OsPythonJobGuard) -> Option<i32> {
        job.terminate();
        match self {
            #[cfg(windows)]
            Self::Win32Handle { handle, .. } => {
                use windows_sys::Win32::Foundation::HANDLE;
                use windows_sys::Win32::System::Threading::{
                    GetExitCodeProcess, INFINITE, TerminateProcess, WaitForSingleObject,
                };
                if *handle == 0 {
                    return None;
                }
                let h = *handle as HANDLE;
                unsafe {
                    let _ = TerminateProcess(h, 1);
                    let _ = WaitForSingleObject(h, INFINITE);
                    let mut code: u32 = 0;
                    if GetExitCodeProcess(h, &mut code) != 0 {
                        Some(code as i32)
                    } else {
                        None
                    }
                }
            }
            #[cfg(not(windows))]
            Self::Unsupported => None,
        }
    }

    fn wait_briefly_then_kill(&mut self, job: &OsPythonJobGuard) -> Option<i32> {
        match self {
            #[cfg(windows)]
            Self::Win32Handle { handle, .. } => {
                use windows_sys::Win32::Foundation::HANDLE;
                use windows_sys::Win32::System::Threading::{
                    GetExitCodeProcess, WaitForSingleObject,
                };
                if *handle == 0 {
                    return None;
                }
                let h = *handle as HANDLE;
                let wait_res = unsafe { WaitForSingleObject(h, 250) };
                if wait_res == 0 {
                    let mut code: u32 = 0;
                    if unsafe { GetExitCodeProcess(h, &mut code) } != 0 {
                        return Some(code as i32);
                    }
                }
                self.kill_and_wait(job)
            }
            #[cfg(not(windows))]
            Self::Unsupported => None,
        }
    }
}

#[cfg(windows)]
impl Drop for ManagedChild {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        let Self::Win32Handle { handle, .. } = self;
        let h = *handle;
        *handle = 0;
        if h != 0 {
            unsafe {
                let _ = CloseHandle(h as HANDLE);
            }
        }
    }
}

struct SpawnedPythonProcess {
    child: ManagedChild,
    job: Arc<OsPythonJobGuard>,
    stdin: fs::File,
    stdout: fs::File,
    stderr: fs::File,
    diagnostics: IsolationDiagnostics,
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
    block.push(0);
    block
}

#[cfg(windows)]
#[repr(C)]
struct SecurityCapabilities {
    app_container_sid: *mut std::ffi::c_void,
    capabilities: *mut std::ffi::c_void,
    capability_count: u32,
    reserved: u32,
}

#[cfg(windows)]
#[repr(C)]
struct StartupInfoExW {
    startup_info: windows_sys::Win32::System::Threading::STARTUPINFOW,
    lp_attribute_list: *mut std::ffi::c_void,
}

#[cfg(windows)]
#[repr(C)]
struct TrusteeW {
    p_multiple_trustee: *mut std::ffi::c_void,
    multiple_trustee_operation: u32,
    trustee_form: u32,
    trustee_type: u32,
    ptstr_name: *mut std::ffi::c_void,
}

#[cfg(windows)]
#[repr(C)]
struct ExplicitAccessW {
    grf_access_permissions: u32,
    grf_access_mode: u32,
    grf_inheritance: u32,
    trustee: TrusteeW,
}

#[cfg(windows)]
#[link(name = "userenv")]
unsafe extern "system" {
    fn CreateAppContainerProfile(
        psz_app_container_name: *const u16,
        psz_display_name: *const u16,
        psz_description: *const u16,
        p_capabilities: *const std::ffi::c_void,
        dw_capability_count: u32,
        pp_sid_app_container_sid: *mut *mut std::ffi::c_void,
    ) -> i32;
    fn DeriveAppContainerSidFromAppContainerName(
        psz_app_container_name: *const u16,
        ppsid_app_container_sid: *mut *mut std::ffi::c_void,
    ) -> i32;
}

#[cfg(windows)]
#[link(name = "advapi32")]
unsafe extern "system" {
    fn FreeSid(p_sid: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    fn ConvertSidToStringSidW(
        sid: *const std::ffi::c_void,
        string_sid: *mut *mut u16,
    ) -> i32;
    fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
        string_security_descriptor: *const u16,
        string_sd_revision: u32,
        security_descriptor: *mut *mut std::ffi::c_void,
        security_descriptor_size: *mut u32,
    ) -> i32;
    fn ConvertSecurityDescriptorToStringSecurityDescriptorW(
        security_descriptor: *const std::ffi::c_void,
        string_sd_revision: u32,
        security_information: u32,
        string_security_descriptor: *mut *mut u16,
        string_security_descriptor_len: *mut u32,
    ) -> i32;
    fn SetFileSecurityW(
        lp_file_name: *const u16,
        security_information: u32,
        p_security_descriptor: *mut std::ffi::c_void,
    ) -> i32;
    fn GetNamedSecurityInfoW(
        p_object_name: *const u16,
        object_type: u32,
        security_info: u32,
        ppsid_owner: *mut *mut std::ffi::c_void,
        ppsid_group: *mut *mut std::ffi::c_void,
        pp_dacl: *mut *mut std::ffi::c_void,
        pp_sacl: *mut *mut std::ffi::c_void,
        pp_security_descriptor: *mut *mut std::ffi::c_void,
    ) -> u32;
    fn SetNamedSecurityInfoW(
        p_object_name: *mut u16,
        object_type: u32,
        security_info: u32,
        psid_owner: *mut std::ffi::c_void,
        psid_group: *mut std::ffi::c_void,
        p_dacl: *mut std::ffi::c_void,
        p_sacl: *mut std::ffi::c_void,
    ) -> u32;
    fn SetEntriesInAclW(
        c_count_of_explicit_entries: u32,
        p_list_of_explicit_entries: *const ExplicitAccessW,
        old_acl: *mut std::ffi::c_void,
        new_acl: *mut *mut std::ffi::c_void,
    ) -> u32;
}

#[cfg(windows)]
#[link(name = "kernel32")]
unsafe extern "system" {
    fn LocalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    fn InitializeProcThreadAttributeList(
        lp_attribute_list: *mut std::ffi::c_void,
        dw_attribute_count: u32,
        dw_flags: u32,
        lp_size: *mut usize,
    ) -> i32;
    fn UpdateProcThreadAttribute(
        lp_attribute_list: *mut std::ffi::c_void,
        dw_flags: u32,
        attribute: usize,
        lp_value: *const std::ffi::c_void,
        cb_size: usize,
        lp_previous_value: *mut std::ffi::c_void,
        lp_return_size: *mut usize,
    ) -> i32;
    fn DeleteProcThreadAttributeList(lp_attribute_list: *mut std::ffi::c_void);
}

#[cfg(windows)]
struct AppContainerSidGuard {
    sid: *mut std::ffi::c_void,
}

#[cfg(windows)]
impl AppContainerSidGuard {
    fn ensure_profile(profile_name: &str) -> Result<Self, String> {
        // HRESULT_FROM_WIN32(ERROR_ALREADY_EXISTS) == 0x800700B7
        const HRESULT_ALREADY_EXISTS: i32 = 0x8007_00B7_u32 as i32;
        let name_w = to_wide_null(profile_name);
        let disp_w = to_wide_null(APP_CONTAINER_DISPLAY_NAME);
        let desc_w = to_wide_null(APP_CONTAINER_DESCRIPTION);
        let mut sid: *mut std::ffi::c_void = std::ptr::null_mut();
        // Zero capabilities: no internetClient, no privateNetworkClientServer, no documentsLibrary.
        let hr = unsafe {
            CreateAppContainerProfile(
                name_w.as_ptr(),
                disp_w.as_ptr(),
                desc_w.as_ptr(),
                std::ptr::null(),
                0,
                &mut sid,
            )
        };
        if hr == 0 && !sid.is_null() {
            return Ok(Self { sid });
        }
        if hr == HRESULT_ALREADY_EXISTS {
            let hr_derive =
                unsafe { DeriveAppContainerSidFromAppContainerName(name_w.as_ptr(), &mut sid) };
            if hr_derive == 0 && !sid.is_null() {
                return Ok(Self { sid });
            }
            return Err(format!(
                "DeriveAppContainerSidFromAppContainerName failed (HRESULT 0x{:08X})",
                hr_derive as u32
            ));
        }
        Err(format!(
            "CreateAppContainerProfile failed (HRESULT 0x{:08X})",
            hr as u32
        ))
    }

    fn as_ptr(&self) -> *mut std::ffi::c_void {
        self.sid
    }

    fn to_string_sid(&self) -> Result<String, String> {
        let mut raw_ptr: *mut u16 = std::ptr::null_mut();
        let ok = unsafe { ConvertSidToStringSidW(self.sid, &mut raw_ptr) };
        if ok == 0 || raw_ptr.is_null() {
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(format!("ConvertSidToStringSidW failed (win32 error {err})"));
        }
        let mut len = 0usize;
        while unsafe { *raw_ptr.add(len) } != 0 {
            len += 1;
        }
        let slice = unsafe { std::slice::from_raw_parts(raw_ptr, len) };
        let s = String::from_utf16_lossy(slice);
        unsafe { LocalFree(raw_ptr.cast()) };
        Ok(s)
    }
}

#[cfg(windows)]
impl Drop for AppContainerSidGuard {
    fn drop(&mut self) {
        if !self.sid.is_null() {
            unsafe {
                let _ = FreeSid(self.sid);
            }
            self.sid = std::ptr::null_mut();
        }
    }
}

/// Applies an exclusive protected DACL to the per-run `isolated_dir`:
/// full control for Owner (`OW`), LocalSystem (`SY`), and this AppContainer SID ONLY.
#[cfg(windows)]
fn apply_app_container_isolated_dir_acl(
    dir: &Path,
    sid_str: &str,
) -> Result<(), String> {
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const PROTECTED_DACL_SECURITY_INFORMATION: u32 = 0x8000_0000;
    let sddl = format!("D:P(A;OICI;FA;;;OW)(A;OICI;FA;;;SY)(A;OICI;FA;;;{sid_str})");
    let sddl_w = to_wide_null(&sddl);
    let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_w.as_ptr(),
            1,
            &mut sd,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 || sd.is_null() {
        let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        return Err(format!(
            "ConvertStringSecurityDescriptorToSecurityDescriptorW failed (win32 error {err})"
        ));
    }
    let dir_w = to_wide_null(&dir.to_string_lossy());
    let assigned = unsafe {
        SetFileSecurityW(
            dir_w.as_ptr(),
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            sd,
        )
    };
    let last_err = if assigned == 0 {
        Some(unsafe { windows_sys::Win32::Foundation::GetLastError() })
    } else {
        None
    };
    unsafe { LocalFree(sd) };
    if let Some(err) = last_err {
        return Err(format!("SetFileSecurityW(isolated_dir) failed (win32 error {err})"));
    }
    Ok(())
}

/// Returns `true` if `dir` is safe to receive a read/execute ACE for the Python
/// runtime (never a drive root, `Users`, user profile root, or Windows dir).
#[cfg(windows)]
fn is_safe_python_runtime_dir_for_acl(dir: &Path) -> bool {
    let norm = dir
        .to_string_lossy()
        .trim_end_matches(['\\', '/'])
        .to_ascii_lowercase();
    let stripped = norm.strip_prefix(r"\\?\").unwrap_or(&norm);
    // Reject drive roots like `c:` and top-level system/profile folders.
    if stripped.len() <= 3 {
        return false;
    }
    let comp_count = Path::new(stripped).components().count();
    if comp_count < 3 {
        return false;
    }
    for env_key in ["USERPROFILE", "HOME", "LOCALAPPDATA", "APPDATA", "WINDIR", "SYSTEMROOT"] {
        if let Some(val) = std::env::var_os(env_key) {
            let env_norm = val
                .to_string_lossy()
                .trim_end_matches(['\\', '/'])
                .to_ascii_lowercase();
            if stripped == env_norm {
                return false;
            }
        }
    }
    if stripped.ends_with(r":\users") || stripped.ends_with(r":\windows") {
        return false;
    }
    true
}

/// Collects the narrow Python runtime directories that need read/execute access
/// for the AppContainer SID (typically `exe.parent()`, plus venv base `home` if
/// `pyvenv.cfg` is present). Never includes user profile or host mounts.
#[cfg(windows)]
fn python_runtime_acl_dirs(exe: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let Some(exe_dir) = exe.parent() else {
        return dirs;
    };
    // Check if this is a virtualenv (`<venv>\Scripts\python.exe` with `pyvenv.cfg` in `<venv>`).
    let mut venv_cfg: Option<PathBuf> = None;
    let direct_cfg = exe_dir.join("pyvenv.cfg");
    if direct_cfg.is_file() {
        venv_cfg = Some(direct_cfg);
        dirs.push(exe_dir.to_path_buf());
    } else if let Some(parent_dir) = exe_dir.parent()
        && parent_dir.join("pyvenv.cfg").is_file()
    {
        venv_cfg = Some(parent_dir.join("pyvenv.cfg"));
        dirs.push(parent_dir.to_path_buf());
    } else {
        dirs.push(exe_dir.to_path_buf());
    }
    if let Some(cfg_path) = venv_cfg
        && let Ok(txt) = fs::read_to_string(&cfg_path)
    {
        for line in txt.lines() {
            if let Some((k, v)) = line.split_once('=')
                && k.trim().eq_ignore_ascii_case("home")
            {
                let home = PathBuf::from(v.trim());
                if home.is_dir() && !dirs.iter().any(|d| d == &home) {
                    dirs.push(home);
                }
            }
        }
    }
    dirs.into_iter()
        .filter(|d| is_safe_python_runtime_dir_for_acl(d))
        .collect()
}

/// Returns `true` when the directory already grants inheritable read+execute to our
/// AppContainer SID or to `ALL APPLICATION PACKAGES` (`AC`), so its ACL can stay untouched.
#[cfg(windows)]
fn dacl_already_grants_app_container_rx(
    security_descriptor: *const std::ffi::c_void,
    sid_str: &str,
) -> bool {
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    let mut raw_ptr: *mut u16 = std::ptr::null_mut();
    let mut len = 0u32;
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            security_descriptor,
            1,
            DACL_SECURITY_INFORMATION,
            &mut raw_ptr,
            &mut len,
        )
    };
    if ok == 0 || raw_ptr.is_null() {
        return false;
    }
    let sddl =
        String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(raw_ptr, len as usize) });
    unsafe { LocalFree(raw_ptr.cast()) };
    sddl_grants_inheritable_rx(sddl.trim_end_matches('\0'), sid_str)
}

#[cfg(windows)]
fn sddl_grants_inheritable_rx(sddl: &str, sid_str: &str) -> bool {
    sddl.split('(').skip(1).any(|ace| {
        let fields: Vec<&str> = ace.split(')').next().unwrap_or("").split(';').collect();
        fields.len() >= 6
            && fields[0] == "A"
            && fields[1].contains("OI")
            && fields[1].contains("CI")
            && matches!(fields[2], "0x1200a9" | "GXGR" | "GRGX" | "FA" | "GA")
            && (fields[5] == "AC" || fields[5] == sid_str)
    })
}

/// Best-effort grants inheritable Read+Execute (`FILE_GENERIC_READ | FILE_GENERIC_EXECUTE`)
/// to our AppContainer SID on the Python runtime directory (cached once per process).
/// System directories such as `C:\Program Files\Python3xx` already grant RX to
/// `ALL APPLICATION PACKAGES`, so `ERROR_ACCESS_DENIED` on system-owned dirs is benign;
/// if the directory truly blocks execution, `CreateProcessW` will fail closed right after.
#[cfg(windows)]
fn ensure_app_container_python_rx_acl(exe: &Path, sid: *mut std::ffi::c_void, sid_str: &str) {
    const SE_FILE_OBJECT: u32 = 1;
    const DACL_SECURITY_INFORMATION: u32 = 0x0000_0004;
    const GRANT_ACCESS: u32 = 1;
    const SUB_CONTAINERS_AND_OBJECTS_INHERIT: u32 = 0x3;
    const TRUSTEE_IS_SID: u32 = 0;
    const TRUSTEE_IS_UNKNOWN: u32 = 0;
    // FILE_GENERIC_READ (0x00120089) | FILE_GENERIC_EXECUTE (0x001200A0) == 0x001200A9
    const FILE_RX_RIGHTS: u32 = 0x0012_00A9;

    static GRANTED_DIRS: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    let cache = GRANTED_DIRS.get_or_init(|| Mutex::new(HashSet::new()));

    for dir in python_runtime_acl_dirs(exe) {
        let key = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if cache.lock().unwrap_or_else(|e| e.into_inner()).contains(&key) {
            continue;
        }
        let mut dir_w = to_wide_null(&dir.to_string_lossy());
        let mut old_dacl: *mut std::ffi::c_void = std::ptr::null_mut();
        let mut sd: *mut std::ffi::c_void = std::ptr::null_mut();
        let get_status = unsafe {
            GetNamedSecurityInfoW(
                dir_w.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut old_dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if get_status != 0 {
            continue;
        }
        // Rewriting the ACL walks the whole Python tree; skip it once access is in place.
        if dacl_already_grants_app_container_rx(sd, sid_str) {
            unsafe { LocalFree(sd) };
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key);
            continue;
        }
        let ea = ExplicitAccessW {
            grf_access_permissions: FILE_RX_RIGHTS,
            grf_access_mode: GRANT_ACCESS,
            grf_inheritance: SUB_CONTAINERS_AND_OBJECTS_INHERIT,
            trustee: TrusteeW {
                p_multiple_trustee: std::ptr::null_mut(),
                multiple_trustee_operation: 0,
                trustee_form: TRUSTEE_IS_SID,
                trustee_type: TRUSTEE_IS_UNKNOWN,
                ptstr_name: sid,
            },
        };
        let mut new_dacl: *mut std::ffi::c_void = std::ptr::null_mut();
        let merge_status = unsafe { SetEntriesInAclW(1, &ea, old_dacl, &mut new_dacl) };
        if merge_status == 0 && !new_dacl.is_null() {
            let set_status = unsafe {
                SetNamedSecurityInfoW(
                    dir_w.as_mut_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    new_dacl,
                    std::ptr::null_mut(),
                )
            };
            unsafe { LocalFree(new_dacl) };
            if set_status == 0 || set_status == 5 {
                // Remember success (0) or system-dir read-only ACL (5 = ACCESS_DENIED)
                // so we don't repeat tree traversal on every Python invocation.
                cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(key);
            }
        }
        if !sd.is_null() {
            unsafe { LocalFree(sd) };
        }
    }
}

#[cfg(windows)]
fn spawn_with_app_container_profile(
    profile_name: &str,
    exe: &Path,
    args: &[&str],
    cwd: &Path,
    env: &BTreeMap<String, String>,
    job: Arc<OsPythonJobGuard>,
    max_memory_bytes: usize,
    max_active_processes: u32,
) -> Result<SpawnedPythonProcess, String> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        PROCESS_INFORMATION, ResumeThread, STARTF_USESTDHANDLES, TerminateProcess,
    };

    const EXTENDED_STARTUPINFO_PRESENT: u32 = 0x0008_0000;
    const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
    const PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES: usize = 0x0002_0009;

    // 1. Obtain zero-capability AppContainer SID.
    let sid_guard = AppContainerSidGuard::ensure_profile(profile_name)
        .map_err(|e| format!("{APP_CONTAINER_UNAVAILABLE_PREFIX}{e}"))?;
    let sid_str = sid_guard
        .to_string_sid()
        .map_err(|e| format!("{APP_CONTAINER_UNAVAILABLE_PREFIX}{e}"))?;

    // 2. Grant R/W exclusively to owner + SYSTEM + AppContainer SID on `isolated_dir`,
    //    and RX on the Python runtime directory only.
    apply_app_container_isolated_dir_acl(cwd, &sid_str)
        .map_err(|e| format!("{APP_CONTAINER_UNAVAILABLE_PREFIX}{e}"))?;
    ensure_app_container_python_rx_acl(exe, sid_guard.as_ptr(), &sid_str);

    // 3. Create inheritable stdio pipes; mark parent ends non-inheritable.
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
        return Err(format!(
            "{APP_CONTAINER_UNAVAILABLE_PREFIX}CreatePipe/SetHandleInformation failed (win32 error {err})"
        ));
    }

    // 4. Build PROC_THREAD_ATTRIBUTE_LIST with zero-capability SECURITY_CAPABILITIES
    //    and explicit HANDLE_LIST (only stdio pipes inherited).
    let mut attr_size: usize = 0;
    unsafe {
        let _ = InitializeProcThreadAttributeList(std::ptr::null_mut(), 2, 0, &mut attr_size);
    }
    if attr_size == 0 {
        let err = unsafe { GetLastError() };
        unsafe {
            for h in [stdin_r, stdin_w, stdout_r, stdout_w, stderr_r, stderr_w] {
                let _ = CloseHandle(h);
            }
        }
        return Err(format!(
            "{APP_CONTAINER_UNAVAILABLE_PREFIX}InitializeProcThreadAttributeList(size) failed (win32 error {err})"
        ));
    }

    let mut attr_buf: Vec<u64> = vec![0u64; attr_size.div_ceil(std::mem::size_of::<u64>())];
    let attr_ptr = attr_buf.as_mut_ptr().cast::<std::ffi::c_void>();
    let ok_init = unsafe { InitializeProcThreadAttributeList(attr_ptr, 2, 0, &mut attr_size) };
    if ok_init == 0 {
        let err = unsafe { GetLastError() };
        unsafe {
            for h in [stdin_r, stdin_w, stdout_r, stdout_w, stderr_r, stderr_w] {
                let _ = CloseHandle(h);
            }
        }
        return Err(format!(
            "{APP_CONTAINER_UNAVAILABLE_PREFIX}InitializeProcThreadAttributeList failed (win32 error {err})"
        ));
    }

    let mut sec_caps = SecurityCapabilities {
        app_container_sid: sid_guard.as_ptr(),
        capabilities: std::ptr::null_mut(),
        capability_count: 0,
        reserved: 0,
    };
    let mut inherited_handles: [HANDLE; 3] = [stdin_r, stdout_w, stderr_w];

    let ok_caps = unsafe {
        UpdateProcThreadAttribute(
            attr_ptr,
            0,
            PROC_THREAD_ATTRIBUTE_SECURITY_CAPABILITIES,
            (&mut sec_caps as *mut SecurityCapabilities).cast(),
            std::mem::size_of::<SecurityCapabilities>(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    let ok_handles = if ok_caps != 0 {
        unsafe {
            UpdateProcThreadAttribute(
                attr_ptr,
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                inherited_handles.as_mut_ptr().cast(),
                std::mem::size_of_val(&inherited_handles),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        }
    } else {
        0
    };
    if ok_caps == 0 || ok_handles == 0 {
        let err = unsafe { GetLastError() };
        unsafe {
            DeleteProcThreadAttributeList(attr_ptr);
            for h in [stdin_r, stdin_w, stdout_r, stdout_w, stderr_r, stderr_w] {
                let _ = CloseHandle(h);
            }
        }
        return Err(format!(
            "{APP_CONTAINER_UNAVAILABLE_PREFIX}UpdateProcThreadAttribute failed (win32 error {err})"
        ));
    }

    let mut startup_ex: StartupInfoExW = unsafe { std::mem::zeroed() };
    startup_ex.startup_info.cb = std::mem::size_of::<StartupInfoExW>() as u32;
    startup_ex.startup_info.dwFlags = STARTF_USESTDHANDLES;
    startup_ex.startup_info.hStdInput = stdin_r;
    startup_ex.startup_info.hStdOutput = stdout_w;
    startup_ex.startup_info.hStdError = stderr_w;
    startup_ex.lp_attribute_list = attr_ptr;

    let mut proc_info: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    let exe_str = exe.to_string_lossy();
    let app_w = to_wide_null(&exe_str);
    let mut cmd_parts = vec![quote_windows_arg(&exe_str)];
    for arg in args {
        cmd_parts.push(quote_windows_arg(arg));
    }
    let mut cmdline_w = to_wide_null(&cmd_parts.join(" "));
    let cwd_w = to_wide_null(&cwd.to_string_lossy());
    // Windows `CreateProcessW` with AppContainer (`BasepAppContainerEnvironmentExtension`)
    // queries `LOCALAPPDATA`/`USERPROFILE` in the supplied environment block and fails
    // with `ERROR_ENVVAR_NOT_FOUND` (203) if missing. Seed them with the isolated cwd
    // (never the real host profile); Windows redirects them to the AppContainer AC folder
    // and our bootstrap shim strips them from `os.environ` before user code runs.
    let mut spawn_env = env.clone();
    let cwd_str = cwd.to_string_lossy().into_owned();
    spawn_env
        .entry("LOCALAPPDATA".to_owned())
        .or_insert_with(|| cwd_str.clone());
    spawn_env
        .entry("USERPROFILE".to_owned())
        .or_insert(cwd_str);
    let env_block = build_unicode_env_block(&spawn_env);

    // 5. Spawn suspended AppContainer child process.
    let ok_create = unsafe {
        CreateProcessW(
            app_w.as_ptr(),
            cmdline_w.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1, // inherit ONLY `inherited_handles` listed in PROC_THREAD_ATTRIBUTE_HANDLE_LIST
            EXTENDED_STARTUPINFO_PRESENT
                | CREATE_NO_WINDOW
                | CREATE_SUSPENDED
                | CREATE_UNICODE_ENVIRONMENT,
            env_block.as_ptr().cast(),
            cwd_w.as_ptr(),
            &startup_ex.startup_info,
            &mut proc_info,
        )
    };
    let create_err = if ok_create == 0 {
        Some(unsafe { GetLastError() })
    } else {
        None
    };

    // Always clean up attribute list and close child-side pipe ends immediately.
    unsafe {
        DeleteProcThreadAttributeList(attr_ptr);
        let _ = CloseHandle(stdin_r);
        let _ = CloseHandle(stdout_w);
        let _ = CloseHandle(stderr_w);
    }

    if let Some(err) = create_err {
        unsafe {
            let _ = CloseHandle(stdin_w);
            let _ = CloseHandle(stdout_r);
            let _ = CloseHandle(stderr_r);
        }
        return Err(format!(
            "{APP_CONTAINER_UNAVAILABLE_PREFIX}CreateProcessW(AppContainer) failed (win32 error {err})"
        ));
    }

    // 6. Assign suspended child process into Job Object BEFORE resuming its main thread.
    if let Err(err) = job.assign_raw_process(proc_info.hProcess) {
        unsafe {
            let _ = TerminateProcess(proc_info.hProcess, 1);
            let _ = CloseHandle(proc_info.hThread);
            let _ = CloseHandle(proc_info.hProcess);
            let _ = CloseHandle(stdin_w);
            let _ = CloseHandle(stdout_r);
            let _ = CloseHandle(stderr_r);
        }
        return Err(format!("{APP_CONTAINER_UNAVAILABLE_PREFIX}{err}"));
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
        return Err(format!(
            "{APP_CONTAINER_UNAVAILABLE_PREFIX}ResumeThread failed (win32 error {err})"
        ));
    }

    // SAFETY: Parent exclusively owns these three pipe handles.
    let stdin = unsafe { fs::File::from_raw_handle(stdin_w.cast()) };
    let stdout = unsafe { fs::File::from_raw_handle(stdout_r.cast()) };
    let stderr = unsafe { fs::File::from_raw_handle(stderr_r.cast()) };

    let diagnostics = IsolationDiagnostics {
        job_object_applied: true,
        ui_restrictions_applied: job.ui_restrictions_applied,
        app_container_applied: true,
        restricted_token_applied: true,
        restricted_token_fallback_reason: None,
        audit_hook_installed: true,
        memory_limit_bytes: max_memory_bytes,
        active_process_limit: max_active_processes.max(1),
        isolated_cwd_used: true,
        scrubbed_env_count: env.len(),
    };

    Ok(SpawnedPythonProcess {
        child: ManagedChild::Win32Handle {
            handle: proc_info.hProcess as usize,
            pid: proc_info.dwProcessId,
        },
        job,
        stdin,
        stdout,
        stderr,
        diagnostics,
    })
}

fn spawn_isolated_python(
    exe: &Path,
    cwd: &Path,
    env: &BTreeMap<String, String>,
    max_memory_bytes: usize,
    max_active_processes: u32,
) -> Result<SpawnedPythonProcess, String> {
    let args = ["-I", "-u", "-X", "utf8", "-c", PYTHON_LOADER_ONE_LINER];
    let job = Arc::new(OsPythonJobGuard::create(
        max_memory_bytes,
        max_active_processes,
    )?);

    #[cfg(windows)]
    {
        // Fail closed on Windows: NEVER silently fall back to an unrestricted Command::new(exe).
        spawn_with_app_container_profile(
            APP_CONTAINER_PROFILE_NAME,
            exe,
            &args,
            cwd,
            env,
            job,
            max_memory_bytes,
            max_active_processes,
        )
    }
    #[cfg(not(windows))]
    {
        let _ = (exe, cwd, env, args, job, max_memory_bytes, max_active_processes);
        Err(format!(
            "{APP_CONTAINER_UNAVAILABLE_PREFIX}当前平台不支持 Windows AppContainer 沙箱，已拒绝以非受限进程运行本机 Python"
        ))
    }
}

/// Comprehensive host-path scrubber for `OsPythonBackend` outputs (`stdout`,
/// `stderr`, `error`, and JSON `value`). Combines `ReadOnlyMounts` scrubbing
/// with extra host roots (`isolated_dir`, Python executable + install root,
/// `output_dir`, and host profile env dirs like `USERPROFILE`/`LOCALAPPDATA`/`TEMP`).
struct OsPythonHostScrubber<'a> {
    mounts: &'a ReadOnlyMounts,
    replacements: Vec<(String, &'static str)>,
}

impl<'a> OsPythonHostScrubber<'a> {
    fn new(
        mounts: &'a ReadOnlyMounts,
        isolated_dir: &Path,
        runtime_executable: &Path,
        output_dir: Option<&Path>,
    ) -> Self {
        let mut pairs: Vec<(String, &'static str)> = Vec::new();
        Self::push_path_variants(&mut pairs, isolated_dir, "/sandbox_tmp");
        Self::push_path_variants(&mut pairs, runtime_executable, "<python>");
        if let Some(py_root) = runtime_executable.parent()
            && py_root.components().count() >= 2
        {
            Self::push_path_variants(&mut pairs, py_root, "<python_root>");
        }
        if let Some(out_dir) = output_dir {
            Self::push_path_variants(&mut pairs, out_dir, "/output");
        }
        for env_key in [
            "LOCALAPPDATA",
            "APPDATA",
            "USERPROFILE",
            "HOME",
            "TEMP",
            "TMP",
        ] {
            if let Some(val) = std::env::var_os(env_key) {
                let path = PathBuf::from(val);
                if path.components().count() >= 2 {
                    Self::push_path_variants(&mut pairs, &path, "<host_dir>");
                }
            }
        }
        // Longest prefixes first so specific dirs win over broader profile roots.
        pairs.sort_by(|a, b| b.0.len().cmp(&a.0.len()).then_with(|| a.0.cmp(&b.0)));
        pairs.dedup_by(|a, b| a.0.eq_ignore_ascii_case(&b.0));
        Self {
            mounts,
            replacements: pairs,
        }
    }

    fn push_path_variants(
        dst: &mut Vec<(String, &'static str)>,
        path: &Path,
        replacement: &'static str,
    ) {
        let mut candidates = vec![path.to_path_buf()];
        if let Ok(canon) = fs::canonicalize(path)
            && canon != path
        {
            candidates.push(canon);
        }
        for cand in candidates {
            let raw = cand.to_string_lossy().into_owned();
            let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
            let trimmed = stripped.trim_end_matches(['\\', '/']);
            if trimmed.len() < 4 {
                continue;
            }
            dst.push((trimmed.to_owned(), replacement));
            let forward = trimmed.replace('\\', "/");
            if forward != trimmed {
                dst.push((forward, replacement));
            }
            let double_bs = trimmed.replace('\\', r"\\");
            if double_bs != trimmed {
                dst.push((double_bs, replacement));
            }
            if raw.starts_with(r"\\?\") {
                let verbatim = raw.trim_end_matches(['\\', '/']);
                if verbatim.len() >= 6 {
                    dst.push((verbatim.to_owned(), replacement));
                }
            }
        }
    }

    fn scrub_extra_only(&self, input: &str) -> String {
        if input.is_empty() || self.replacements.is_empty() {
            return input.to_owned();
        }
        let mut current = input.to_owned();
        for (needle, replacement) in &self.replacements {
            let needle_lower = needle.to_ascii_lowercase();
            let cur_lower = current.to_ascii_lowercase();
            if !cur_lower.contains(&needle_lower) {
                continue;
            }
            let mut rebuilt = String::with_capacity(current.len());
            let mut cursor = 0usize;
            while let Some(rel) = cur_lower[cursor..].find(&needle_lower) {
                let start = cursor + rel;
                rebuilt.push_str(&current[cursor..start]);
                rebuilt.push_str(replacement);
                cursor = start + needle_lower.len();
            }
            rebuilt.push_str(&current[cursor..]);
            current = rebuilt;
        }
        current
    }

    fn scrub_str(&self, raw: &str) -> String {
        let mount_cleaned = self.mounts.sanitize_error(raw);
        self.scrub_extra_only(&mount_cleaned)
    }

    fn scrub_json(&self, val: &mut JsonValue) {
        sanitize_json_with_mounts(val, self.mounts);
        self.scrub_json_extra(val);
    }

    fn scrub_json_extra(&self, val: &mut JsonValue) {
        match val {
            JsonValue::String(s) => {
                let cleaned = self.scrub_extra_only(s);
                if cleaned != *s {
                    *s = cleaned;
                }
            }
            JsonValue::Array(items) => {
                for item in items.iter_mut() {
                    self.scrub_json_extra(item);
                }
            }
            JsonValue::Object(map) => {
                let old_map = std::mem::take(map);
                for (k, mut v) in old_map {
                    let clean_k = self.scrub_extra_only(&k);
                    self.scrub_json_extra(&mut v);
                    map.insert(clean_k, v);
                }
            }
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
        }
    }
}

fn capture_bounded_stderr(mut stderr: fs::File) -> String {
    let mut captured = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if captured.len() < OS_PY_MAX_STDERR_CAPTURE_BYTES {
                    let take = (OS_PY_MAX_STDERR_CAPTURE_BYTES - captured.len()).min(n);
                    captured.extend_from_slice(&chunk[..take]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&captured).into_owned()
}

fn record_kill_reason(slot: &AtomicU8, reason: u8) {
    let _ = slot.compare_exchange(KILL_NONE, reason, Ordering::SeqCst, Ordering::SeqCst);
}

#[allow(clippy::too_many_arguments)]
fn spawn_ospy_watchdog(
    job: Arc<OsPythonJobGuard>,
    cancel: CancelToken,
    started: Instant,
    wall_timeout: Duration,
    idle_timeout_ms: u64,
    progress: Arc<SandboxProgress>,
    done_flag: Arc<AtomicBool>,
    kill_reason: Arc<AtomicU8>,
) -> Option<thread::JoinHandle<()>> {
    thread::Builder::new()
        .name("ai-ospy-watchdog".into())
        .spawn(move || {
            while !done_flag.load(Ordering::SeqCst) {
                if cancel.is_cancelled() {
                    record_kill_reason(&kill_reason, KILL_CANCELLED);
                    job.terminate();
                    break;
                }
                if started.elapsed() >= wall_timeout {
                    record_kill_reason(&kill_reason, KILL_WALL_TIMEOUT);
                    job.terminate();
                    break;
                }
                if idle_timeout_ms > 0 && progress.idle_elapsed_ms() >= idle_timeout_ms {
                    record_kill_reason(&kill_reason, KILL_IDLE_TIMEOUT);
                    job.terminate();
                    break;
                }
                let wall_rem = wall_timeout.saturating_sub(started.elapsed());
                let mut wait = wall_rem.min(OS_PY_WATCHDOG_POLL_INTERVAL);
                if idle_timeout_ms > 0 {
                    let idle_rem = idle_timeout_ms.saturating_sub(progress.idle_elapsed_ms());
                    wait = wait.min(Duration::from_millis(idle_rem));
                }
                let wait = wait.max(Duration::from_millis(1));
                match job.wait_for_job_event(wait) {
                    JobWaitOutcome::MemoryLimitExceeded => {
                        record_kill_reason(&kill_reason, KILL_OOM);
                        job.terminate();
                        break;
                    }
                    JobWaitOutcome::Stopped if done_flag.load(Ordering::SeqCst) => break,
                    _ => {}
                }
            }
        })
        .ok()
}

// ============================================================================
// OsPythonBackend
// ============================================================================

/// Optional Windows OS-sandboxed Python backend implementing [`CodeExecutionBackend`].
#[derive(Clone, Debug)]
pub struct OsPythonBackend {
    config: OsPythonConfig,
    detected: Arc<OnceLock<Option<DetectedPythonRuntime>>>,
}

impl OsPythonBackend {
    /// Creates an [`OsPythonBackend`], validating `config.python_exe` when provided
    /// or auto-detecting a local Python 3.8+ runtime otherwise.
    #[must_use]
    pub fn new(config: OsPythonConfig) -> Self {
        let detected = detect_python_runtime(config.python_exe.as_deref());
        Self::from_detected(config, detected)
    }

    /// Creates an [`OsPythonBackend`] from an already-probed [`DetectedPythonRuntime`]
    /// without spawning any detection subprocesses on the caller thread.
    #[must_use]
    pub fn from_detected(
        config: OsPythonConfig,
        detected: Option<DetectedPythonRuntime>,
    ) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(detected);
        Self {
            config,
            detected: Arc::new(cell),
        }
    }

    /// Creates an [`OsPythonBackend`] whose runtime detection is deferred lazily until
    /// first use on a worker thread (never blocks the UI thread during session setup).
    #[must_use]
    pub fn new_lazy(config: OsPythonConfig) -> Self {
        Self {
            config,
            detected: Arc::new(OnceLock::new()),
        }
    }

    /// Creates an [`OsPythonBackend`] without probing the host filesystem (marks unavailable).
    #[must_use]
    pub fn unavailable(config: OsPythonConfig) -> Self {
        Self::from_detected(config, None)
    }

    fn resolve_detected(&self) -> Option<&DetectedPythonRuntime> {
        self.detected
            .get_or_init(|| detect_python_runtime(self.config.python_exe.as_deref()))
            .as_ref()
    }

    /// Non-blocking peek at an already-completed detection result (`None` while unprobed).
    #[must_use]
    pub fn detected_cached(&self) -> Option<Option<&DetectedPythonRuntime>> {
        self.detected.get().map(Option::as_ref)
    }

    #[must_use]
    pub fn config(&self) -> &OsPythonConfig {
        &self.config
    }

    #[must_use]
    pub fn detected_executable(&self) -> Option<&PathBuf> {
        self.resolve_detected().map(|d| &d.executable)
    }

    #[must_use]
    pub fn detected_runtime(&self) -> Option<&DetectedPythonRuntime> {
        self.resolve_detected()
    }

    fn execute_single_attempt(
        &self,
        req: &CodeExecRequest,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
        shared_snapshot: Option<&SandboxSnapshot>,
    ) -> Result<SliceAttemptOutcome, String> {
        let started = Instant::now();
        let Some(runtime) = self.resolve_detected() else {
            return Err("未配置或未找到可用的本机 Python 解释器".to_owned());
        };
        if req.code.trim().is_empty() || req.code.len() > OS_PY_MAX_CODE_BYTES {
            return Err(format!(
                "脚本为空或超过最大长度限制（{} 字节）",
                OS_PY_MAX_CODE_BYTES
            ));
        }
        if cancel.is_cancelled() {
            return Ok(ospy_cancelled_attempt(0));
        }

        let mount_specs = mount_specs_from_attachments(&req.mounts);
        let mounts = ReadOnlyMounts::from_specs(&mount_specs)
            .map_err(|e| format!("初始化沙箱挂载失败：{e}"))?;
        let output_spec = if req.allow_disk_exports {
            req.output_dir.clone().map(OutputDirSpec::new_lazy)
        } else {
            None
        };

        let owned_snapshot;
        let snapshot: &SandboxSnapshot = match shared_snapshot {
            Some(s) => s,
            None => {
                owned_snapshot = req.capture_snapshot(host, cancel)?;
                &owned_snapshot
            }
        };
        let snapshot_revision = snapshot.revision;
        let wb = workbook_from_snapshot(snapshot)?;

        let sbx_cancel = link_sandbox_cancel(cancel);
        let progress = Arc::new(SandboxProgress::new());
        let bridge = bridge_from_snapshot(snapshot, &mount_specs, output_spec)?
            .with_report_history(cancel.report_history())
            .with_progress(Arc::clone(&progress))
            .with_cancel(sbx_cancel);

        let mut guarded_host = GuardedSandboxHost::new(
            bridge,
            wb,
            snapshot.active_sheet_idx,
            req.allow_workbook_writes,
            req.allow_disk_exports,
            Arc::clone(&progress),
            if req.summary.trim().is_empty() {
                "执行本机隔离 Python 脚本"
            } else {
                req.summary.as_str()
            },
            None,
            None,
            on_progress,
        );

        let isolated_dir = IsolatedRunDir::create("run")?;
        let scrubbed_env = build_scrubbed_env(&current_parent_env(), isolated_dir.path());
        let limits = build_sandbox_limits(req);
        let wall_timeout_ms = req
            .timeout_ms
            .filter(|&ms| ms > 0)
            .unwrap_or(self.config.wall_timeout_ms)
            .max(100);
        let wall_timeout = Duration::from_millis(wall_timeout_ms);
        let idle_timeout_ms = DEFAULT_IDLE_TIMEOUT_MS.min(wall_timeout_ms);
        let max_mem = req
            .max_memory_bytes
            .filter(|&m| m > 0)
            .unwrap_or(self.config.max_memory_bytes)
            .min(self.config.max_memory_bytes.max(limits.max_process_memory_bytes));

        let mut spawned = spawn_isolated_python(
            &runtime.executable,
            isolated_dir.path(),
            &scrubbed_env,
            max_mem,
            self.config.max_active_processes,
        )?;
        let worker_pid = spawned.child.pid();

        // Register preemptive Weak interrupt so cancel.cancel() terminates Job Object instantly.
        let job_weak: Weak<OsPythonJobGuard> = Arc::downgrade(&spawned.job);
        cancel.register_interrupt(move || {
            if let Some(job) = job_weak.upgrade() {
                job.terminate();
            }
        });

        let stderr_handle = thread::Builder::new()
            .name("ai-ospy-stderr".into())
            .spawn(move || capture_bounded_stderr(spawned.stderr))
            .ok();

        let done_flag = Arc::new(AtomicBool::new(false));
        let kill_reason = Arc::new(AtomicU8::new(KILL_NONE));
        let watchdog = spawn_ospy_watchdog(
            Arc::clone(&spawned.job),
            cancel.clone(),
            started,
            wall_timeout,
            idle_timeout_ms,
            Arc::clone(&progress),
            Arc::clone(&done_flag),
            Arc::clone(&kill_reason),
        );

        // Stream bootstrap shim on line 0, then enter framed JSON-lines IPC loop.
        let mut child_stdin = spawned.stdin;
        let mut child_stdout = BufReader::new(spawned.stdout);
        let protocol_res = (|| -> Result<ProtocolRunOutcome, io::Error> {
            let shim_line = serde_json::to_string(PYTHON_BOOTSTRAP_SHIM)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
            child_stdin.write_all(shim_line.as_bytes())?;
            child_stdin.write_all(b"\n")?;
            child_stdin.flush()?;

            run_os_python_protocol(
                &mut child_stdout,
                &mut child_stdin,
                &req.code,
                &mut guarded_host,
                &mounts,
                &progress,
                cancel,
                wall_timeout,
                idle_timeout_ms,
                started,
            )
        })();

        done_flag.store(true, Ordering::SeqCst);
        spawned.job.wake_watchdog();
        if let Some(handle) = watchdog {
            let _ = handle.join();
        }
        drop(child_stdin);
        drop(child_stdout);

        spawned.job.drain_oom_events();
        let oom_violated = spawned.job.is_oom_violated();
        let peak_mem = spawned.job.peak_memory_bytes().unwrap_or(0);
        let reason = kill_reason.load(Ordering::SeqCst);
        let exit_code = if protocol_res.is_ok() && reason == KILL_NONE && !oom_violated {
            spawned.child.wait_briefly_then_kill(&spawned.job)
        } else {
            spawned.child.kill_and_wait(&spawned.job)
        };
        let captured_stderr = stderr_handle
            .and_then(|h| h.join().ok())
            .unwrap_or_default();
        let scrubber = OsPythonHostScrubber::new(
            &mounts,
            isolated_dir.path(),
            &runtime.executable,
            req.output_dir.as_deref(),
        );
        let sanitized_stderr = scrubber.scrub_str(&captured_stderr);
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        guarded_host.flush_progress();
        if let Err(err) = guarded_host.record_reads(host, snapshot_revision, cancel) {
            return guarded_host.rejected_reads(snapshot_revision, err, false);
        }
        let cleared_non_blank = guarded_host.cleared_non_blank_cells(wb);
        let bridge = guarded_host.into_bridge();
        let host_stats = bridge.stats().clone();
        let image_payload_bytes = bridge.image_payload_bytes();
        let file_verification = bridge.file_verification();
        let output_root = bridge.output_root().map(Path::to_path_buf);
        let exported_files =
            exported_records_from_created(output_root.as_deref(), bridge.exported_files());
        let diagnostics = spawned.diagnostics;

        if reason == KILL_CANCELLED || cancel.is_cancelled() {
            return Ok(SliceAttemptOutcome {
                exec: CodeExecOutcome {
                    ok: false,
                    value: JsonValue::Null,
                    stdout: String::new(),
                    error: Some("本机隔离 Python 执行已取消。".to_owned()),
                    error_code: Some("cancelled".to_owned()),
                    steering_hint: Some("执行已按用户请求终止，无未提交的工作簿修改。".to_owned()),
                    elapsed_ms,
                    host_elapsed_ms: 0,
                    session_reset: true,
                    staged_patch: None,
                    exported_files,
                    slice_report: None,
                    extra_metadata: json!({
                        "backend": "os_python",
                        "worker_pid": worker_pid,
                        "isolation": diagnostics,
                    }),
                },
                snapshot_revision: Some(snapshot_revision),
                peak_memory_bytes: peak_mem,
                image_payload_bytes,
                cells_written: host_stats.cells_written,
                images_inserted: host_stats.images_inserted,
                host_calls: host_stats.host_calls,
            });
        }

        if reason == KILL_OOM || oom_violated {
            let limit_mb = (max_mem / (1024 * 1024)).max(1);
            return Ok(SliceAttemptOutcome {
                exec: CodeExecOutcome {
                    ok: false,
                    value: JsonValue::Null,
                    stdout: String::new(),
                    error: Some(format!(
                        "MemoryError: 本机隔离 Python 子进程超出内存上限（{limit_mb} MB），已安全终止"
                    )),
                    error_code: Some("memory_limit".to_owned()),
                    steering_hint: Some("请缩小 batch_size 或使用 slice 参数分批处理。".to_owned()),
                    elapsed_ms,
                    host_elapsed_ms: 0,
                    session_reset: true,
                    staged_patch: None,
                    exported_files,
                    slice_report: None,
                    extra_metadata: json!({
                        "backend": "os_python",
                        "worker_pid": worker_pid,
                        "peak_process_memory_bytes": peak_mem,
                        "isolation": diagnostics,
                    }),
                },
                snapshot_revision: Some(snapshot_revision),
                peak_memory_bytes: peak_mem,
                image_payload_bytes,
                cells_written: host_stats.cells_written,
                images_inserted: host_stats.images_inserted,
                host_calls: host_stats.host_calls,
            });
        }

        if reason == KILL_WALL_TIMEOUT || reason == KILL_IDLE_TIMEOUT {
            let kind_str = if reason == KILL_IDLE_TIMEOUT {
                "空闲超时"
            } else {
                "总时长超时"
            };
            return Ok(SliceAttemptOutcome {
                exec: CodeExecOutcome {
                    ok: false,
                    value: JsonValue::Null,
                    stdout: String::new(),
                    error: Some(format!(
                        "TimeoutError: 本机隔离 Python {kind_str}（已耗时 {elapsed_ms} ms），子进程已安全终止"
                    )),
                    error_code: Some("timeout".to_owned()),
                    steering_hint: Some("请缩小批大小或使用 slice 分批执行。".to_owned()),
                    elapsed_ms,
                    host_elapsed_ms: 0,
                    session_reset: true,
                    staged_patch: None,
                    exported_files,
                    slice_report: None,
                    extra_metadata: json!({
                        "backend": "os_python",
                        "worker_pid": worker_pid,
                        "isolation": diagnostics,
                    }),
                },
                snapshot_revision: Some(snapshot_revision),
                peak_memory_bytes: peak_mem,
                image_payload_bytes,
                cells_written: host_stats.cells_written,
                images_inserted: host_stats.images_inserted,
                host_calls: host_stats.host_calls,
            });
        }

        match protocol_res {
            Ok(mut outcome) if outcome.ok => {
                scrubber.scrub_json(&mut outcome.value);
                let stdout = scrubber.scrub_str(&outcome.stdout);
                let patch = bridge.into_patch();
                let staged_patch = box_staged_patch(patch, wb, cleared_non_blank);
                Ok(SliceAttemptOutcome {
                    exec: CodeExecOutcome {
                        ok: true,
                        value: outcome.value,
                        stdout,
                        error: None,
                        error_code: None,
                        steering_hint: None,
                        elapsed_ms,
                        host_elapsed_ms: outcome.host_elapsed_ms,
                        session_reset: true,
                        staged_patch,
                        exported_files,
                        slice_report: None,
                        extra_metadata: json!({
                            "backend": "os_python",
                            "python_version": outcome.python_version,
                            "worker_pid": worker_pid,
                            "stats": host_stats,
                            "peak_process_memory_bytes": peak_mem,
                            "file_verification": file_verification,
                            "isolation": diagnostics,
                        }),
                    },
                    snapshot_revision: Some(snapshot_revision),
                    peak_memory_bytes: peak_mem,
                    image_payload_bytes,
                    cells_written: host_stats.cells_written,
                    images_inserted: host_stats.images_inserted,
                    host_calls: host_stats.host_calls,
                })
            }
            Ok(outcome) => {
                let raw_message = outcome
                    .error
                    .unwrap_or_else(|| "Python 脚本运行出错".to_owned());
                let message = scrubber.scrub_str(&raw_message);
                let stdout = scrubber.scrub_str(&outcome.stdout);
                let err_code = if outcome.error_type.as_deref() == Some("MemoryError") {
                    "memory_limit"
                } else if is_image_limit_error(&message) {
                    "image_limit"
                } else {
                    "script_error"
                };
                Ok(SliceAttemptOutcome {
                    exec: CodeExecOutcome {
                        ok: false,
                        value: JsonValue::Null,
                        stdout,
                        error: Some(message),
                        error_code: Some(err_code.to_owned()),
                        steering_hint: Some(
                            "本机隔离 Python 脚本报错，工作簿未发生写入，请根据错误信息修正脚本。".to_owned(),
                        ),
                        elapsed_ms,
                        host_elapsed_ms: outcome.host_elapsed_ms,
                        session_reset: true,
                        staged_patch: None,
                        exported_files,
                        slice_report: None,
                        extra_metadata: json!({
                            "backend": "os_python",
                            "python_version": outcome.python_version,
                            "error_type": outcome.error_type,
                            "worker_pid": worker_pid,
                            "stats": host_stats,
                            "peak_process_memory_bytes": peak_mem,
                            "isolation": diagnostics,
                        }),
                    },
                    snapshot_revision: Some(snapshot_revision),
                    peak_memory_bytes: peak_mem,
                    image_payload_bytes,
                    cells_written: host_stats.cells_written,
                    images_inserted: host_stats.images_inserted,
                    host_calls: host_stats.host_calls,
                })
            }
            Err(io_err) => {
                let mut detail = format!("本机隔离 Python 进程通信中断：{io_err}");
                if !sanitized_stderr.trim().is_empty() {
                    detail.push_str(&format!("; stderr: {}", sanitized_stderr.trim()));
                } else if let Some(code) = exit_code {
                    detail.push_str(&format!(" (exit code {code})"));
                }
                let detail = scrubber.scrub_str(&detail);
                let is_oom_stderr = sanitized_stderr.to_ascii_lowercase().contains("memoryerror")
                    || (max_mem > 0 && peak_mem.saturating_mul(4) >= max_mem.saturating_mul(3));
                Ok(SliceAttemptOutcome {
                    exec: CodeExecOutcome {
                        ok: false,
                        value: JsonValue::Null,
                        stdout: String::new(),
                        error: Some(detail),
                        error_code: Some(if is_oom_stderr {
                            "memory_limit".to_owned()
                        } else {
                            "worker_failed".to_owned()
                        }),
                        steering_hint: Some(
                            "子进程异常退出，工作簿未受影响，请检查脚本或缩小处理规模。".to_owned(),
                        ),
                        elapsed_ms,
                        host_elapsed_ms: 0,
                        session_reset: true,
                        staged_patch: None,
                        exported_files,
                        slice_report: None,
                        extra_metadata: json!({
                            "backend": "os_python",
                            "worker_pid": worker_pid,
                            "exit_code": exit_code,
                            "peak_process_memory_bytes": peak_mem,
                            "isolation": diagnostics,
                        }),
                    },
                    snapshot_revision: Some(snapshot_revision),
                    peak_memory_bytes: peak_mem,
                    image_payload_bytes,
                    cells_written: host_stats.cells_written,
                    images_inserted: host_stats.images_inserted,
                    host_calls: host_stats.host_calls,
                })
            }
        }
    }
}

fn ospy_cancelled_attempt(elapsed_ms: u64) -> SliceAttemptOutcome {
    SliceAttemptOutcome {
        exec: CodeExecOutcome {
            ok: false,
            value: JsonValue::Null,
            stdout: String::new(),
            error: Some("本机隔离 Python 执行已取消。".to_owned()),
            error_code: Some("cancelled".to_owned()),
            steering_hint: Some("执行已取消，无未提交修改。".to_owned()),
            elapsed_ms,
            host_elapsed_ms: 0,
            session_reset: true,
            staged_patch: None,
            exported_files: Vec::new(),
            slice_report: None,
            extra_metadata: json!({"backend": "os_python"}),
        },
        snapshot_revision: None,
        peak_memory_bytes: 0,
        image_payload_bytes: 0,
        cells_written: 0,
        images_inserted: 0,
        host_calls: 0,
    }
}

impl CodeExecutionBackend for OsPythonBackend {
    fn kind(&self) -> SandboxBackendKind {
        SandboxBackendKind::OsPython
    }

    fn is_available(&self) -> bool {
        self.resolve_detected()
            .is_some_and(|rt| rt.executable.is_file())
    }

    fn capabilities_summary(&self) -> String {
        match self.resolve_detected() {
            Some(rt) => format!(
                "Windows OS-sandboxed Python {} (source={}; AppContainer zero-capability + Job Object + PEP 578 audit hook + WorkbookBridge IPC)",
                rt.version, rt.source
            ),
            None => "Windows OS-sandboxed Python (unavailable)".to_owned(),
        }
    }

    fn preflight(&self, code: &str) -> Result<(), String> {
        if !self.is_available() {
            return Err("未配置或未找到可用的本机 Python 解释器".to_owned());
        }
        if code.trim().is_empty() || code.len() > OS_PY_MAX_CODE_BYTES {
            return Err("脚本为空或超过允许的最大长度".to_owned());
        }
        ruff_python_parser::parse_module(code)
            .map(drop)
            .map_err(|e| format!("Python 语法错误：{e}"))
    }

    fn execute(
        &self,
        req: CodeExecRequest,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
    ) -> Result<CodeExecOutcome, String> {
        if !self.is_available() {
            return Err("未配置或未找到可用的本机 Python 解释器".to_owned());
        }
        if let Some(spec) = req.slice.clone() {
            self.preflight(&req.code)?;
            let shared_export_snapshot = if spec.mode == SliceMode::Export {
                Some(req.capture_snapshot(host, cancel)?)
            } else {
                None
            };
            return InternalizedSliceRunner::execute(
                &req,
                &spec,
                host,
                cancel,
                on_progress,
                |slice_req, _start, _end, progress_cb| {
                    self.execute_single_attempt(
                        &slice_req,
                        host,
                        cancel,
                        progress_cb,
                        shared_export_snapshot.as_ref(),
                    )
                },
            );
        }
        let attempt = self.execute_single_attempt(&req, host, cancel, on_progress, None)?;
        Ok(attempt.exec)
    }

    fn reset_session(&self) {
        // OsPythonBackend runs each invocation in a fresh isolated OS process.
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod m5p1;

#[cfg(test)]
mod tests {
    use std::io::Cursor;
    use std::sync::atomic::{AtomicU64, Ordering};

    use sheetcore::model::{Cell, Sheet, Value, Workbook};

    use super::*;
    use crate::ai_runtime::patch::{
        CollabDeliveryStatus, PatchCommitReceipt, PatchCommitStats, PatchPreview,
        PendingRoomTxKind, WorkbookPatch,
    };
    use crate::ai_runtime::protocol::{AttachmentRef, WorkbookRevision};
    use crate::ai_runtime::traits::{
        ReadQuery, SandboxSnapshot, StagedSandboxPatchBox, StaleCheckResult, WorkbookEnvSnapshot,
    };
    use crate::ai_sandbox::host_ops::StagedWorkbookPatch;
    use crate::test_env::TestEnv;

    pub(super) struct SimpleHost {
        wb: Workbook,
        revision: AtomicU64,
    }

    impl SimpleHost {
        fn new() -> Self {
            let mut wb = Workbook::new_blank();
            let mut sh = Sheet::new("Ledger");
            sh.set(0, 0, Cell { value: Value::Text("Account".into()), formula: None });
            sh.set(0, 1, Cell { value: Value::Text("Balance".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("Cash".into()), formula: None });
            sh.set(1, 1, Cell { value: Value::Number(1250.5_f64), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("Receivable".into()), formula: None });
            sh.set(2, 1, Cell { value: Value::Number(749.5_f64), formula: None });
            wb.sheets = vec![sh];
            Self { wb, revision: AtomicU64::new(1) }
        }

        pub(super) fn with(wb: Workbook) -> Self {
            Self { wb, revision: AtomicU64::new(1) }
        }
    }

    impl WorkbookHostPort for SimpleHost {
        fn current_revision(&self) -> Result<WorkbookRevision, String> {
            Ok(WorkbookRevision::new(7, self.revision.load(Ordering::SeqCst), 1))
        }
        fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
            Ok(WorkbookEnvSnapshot::default())
        }
        fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
            Ok(StaleCheckResult {
                is_stale: expected != WorkbookRevision::new(7, 1, 1),
                current_revision: WorkbookRevision::new(7, 1, 1),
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
            Ok(SandboxSnapshot::new(
                self.current_revision()?,
                true,
                0,
                self.wb.clone(),
            ))
        }
        fn commit_staged_sandbox_patch(
            &self,
            patch: StagedSandboxPatchBox,
            _expected_revision: Option<WorkbookRevision>,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            let boxed = patch
                .downcast::<StagedWorkbookPatch>()
                .map_err(|_| "expected StagedWorkbookPatch".to_owned())?;
            Ok(PatchCommitReceipt {
                summary: boxed.summary_lines().join("；"),
                mutated_workbook: !boxed.is_empty(),
                undo_ids: vec![42],
                collab: CollabDeliveryStatus::LocalCommitted,
                revision_after: WorkbookRevision::new(
                    7, self.revision.fetch_add(1, Ordering::SeqCst) + 1, 1,
                ),
                active_sheet: "Ledger".to_owned(),
                stats: PatchCommitStats {
                    cells_written: boxed.stats().cells_written,
                    ..PatchCommitStats::default()
                },
                details: json!({}),
            })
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

    #[test]
    fn env_scrubbing_strips_all_sensitive_vars_and_sets_python_isolation_vars() {
        let env_dir = Path::new(r"C:\Temp\cellan-isolated");
        let parent = vec![
            ("SYSTEMROOT".to_owned(), r"C:\Windows".to_owned()),
            ("WINDIR".to_owned(), r"C:\Windows".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-secret".to_owned()),
            ("DEEPSEEK_TOKEN".to_owned(), "tok-123".to_owned()),
            ("MY_SECRET_VALUE".to_owned(), "s3cr3t".to_owned()),
            ("HTTPS_PROXY".to_owned(), "http://user:pass@proxy:8080".to_owned()),
            ("USERPROFILE".to_owned(), r"C:\Users\Alice".to_owned()),
            ("LOCALAPPDATA".to_owned(), r"C:\Users\Alice\AppData\Local".to_owned()),
            ("CELLAN_PRIVATE_KEY".to_owned(), "priv".to_owned()),
            ("RANDOM_EXTRA".to_owned(), "dropme".to_owned()),
        ];

        let scrubbed = build_scrubbed_env(&parent, env_dir);
        assert_eq!(scrubbed.get("SYSTEMROOT").map(String::as_str), Some(r"C:\Windows"));
        assert_eq!(scrubbed.get("PYTHONNOUSERSITE").map(String::as_str), Some("1"));
        assert_eq!(scrubbed.get("PYTHONDONTWRITEBYTECODE").map(String::as_str), Some("1"));
        assert_eq!(scrubbed.get("PYTHONUTF8").map(String::as_str), Some("1"));
        assert_eq!(scrubbed.get("PYTHONIOENCODING").map(String::as_str), Some("utf-8"));
        assert_eq!(
            scrubbed.get("TEMP").map(String::as_str),
            Some(r"C:\Temp\cellan-isolated")
        );
        for forbidden in [
            "OPENAI_API_KEY",
            "DEEPSEEK_TOKEN",
            "MY_SECRET_VALUE",
            "HTTPS_PROXY",
            "USERPROFILE",
            "LOCALAPPDATA",
            "CELLAN_PRIVATE_KEY",
            "RANDOM_EXTRA",
        ] {
            assert!(
                !scrubbed.contains_key(forbidden),
                "sensitive/unlisted env var {forbidden} leaked"
            );
        }
    }

    #[test]
    fn framed_stdio_ipc_bridge_protocol_roundtrips_workbook_bridge_in_memory() {
        let host = SimpleHost::new();
        let mounts = ReadOnlyMounts::from_specs(&[]).unwrap();
        let mut bridge = WorkbookBridge::from_workbook(&host.wb, 0, &[], None).unwrap();
        let progress = SandboxProgress::new();
        let cancel = CancelToken::new();

        // Simulate a worker sending Ready -> HostCall(wb_sheets) -> HostCall(wb_set_cell) -> Finished.
        let mut incoming = String::new();
        incoming.push_str(&format!(
            "{OS_PY_FRAME_PREFIX}{}\n",
            json!({"type": "ready", "pid": 9999, "python_version": "3.13.0"})
        ));
        incoming.push_str(&format!(
            "{OS_PY_FRAME_PREFIX}{}\n",
            json!({"type": "host_call", "id": 1, "name": "wb_sheets", "args": [], "kwargs": {}})
        ));
        incoming.push_str(&format!(
            "{OS_PY_FRAME_PREFIX}{}\n",
            json!({"type": "host_call", "id": 2, "name": "wb_set_cell", "args": [4, 2, 2000.0_f64], "kwargs": {"sheet": "Ledger"}})
        ));
        incoming.push_str(&format!(
            "{OS_PY_FRAME_PREFIX}{}\n",
            json!({"type": "finished", "ok": true, "value": {"total": 2000}, "stdout": "done\n", "error": null, "error_type": null})
        ));

        let mut reader = BufReader::new(Cursor::new(incoming.into_bytes()));
        let mut writer = Vec::<u8>::new();
        let outcome = run_os_python_protocol(
            &mut reader,
            &mut writer,
            "wb_sheets()",
            &mut bridge,
            &mounts,
            &progress,
            &cancel,
            Duration::from_secs(10),
            10_000,
            Instant::now(),
        )
        .expect("protocol run");

        assert!(outcome.ok);
        assert_eq!(outcome.value, json!({"total": 2000}));
        assert_eq!(outcome.stdout, "done\n");
        assert_eq!(bridge.stats().cells_written, 1);

        // Verify parent sent Exec + 2 HostReply frames.
        let sent_text = String::from_utf8(writer).unwrap();
        let frames: Vec<JsonValue> = sent_text
            .lines()
            .filter_map(|l| l.strip_prefix(OS_PY_FRAME_PREFIX))
            .map(|j| serde_json::from_str(j).unwrap())
            .collect();
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0]["type"], json!("exec"));
        assert_eq!(frames[1]["type"], json!("host_reply"));
        assert_eq!(frames[1]["status"], json!("ok"));
        assert_eq!(frames[2]["type"], json!("host_reply"));
        assert_eq!(frames[2]["status"], json!("ok"));

        let patch = bridge.into_patch();
        assert!(!patch.is_empty());
        assert_eq!(patch.stats().cells_written, 1);
    }

    #[test]
    fn os_python_real_subprocess_isolation_bridge_and_cancellation() {
        let env = TestEnv::new("os-python-real");
        let backend = OsPythonBackend::new(OsPythonConfig::default());
        if !backend.is_available() {
            // Gracefully skip subprocess smoke on hosts without local Python 3.8+.
            return;
        }

        let host = SimpleHost::new();
        let cancel = CancelToken::new();
        let out_dir = env.path("exports");

        // 1. Verify full Python stdlib (decimal, itertools, yield) + WorkbookBridge + scrubbed env + /output export.
        let req = CodeExecRequest {
            expected_revision: Some(host.current_revision().unwrap()),
            code: r#"
import os
from decimal import Decimal

def gen_vals(rows):
    for r in rows:
        yield Decimal(str(r[1]))

data = wb_read_range('Ledger', 'A2:B3')
total = sum(gen_vals(data['values']))
wb_set_cell(4, 1, 'Total', sheet='Ledger', bold=True)
wb_set_cell(4, 2, float(total), sheet='Ledger')
export_new_xlsx('summary.xlsx', {'Summary': [['Total', float(total)]]})
print('ospy-ok', total)
{
    'total': float(total),
    'has_secret': 'OPENAI_API_KEY' in os.environ,
    'has_userprofile': 'USERPROFILE' in os.environ,
    'py_utf8': os.environ.get('PYTHONUTF8'),
}
"#
            .to_owned(),
            summary: "os python smoke".to_owned(),
            backend: SandboxBackendKind::OsPython,
            mounts: Vec::new(),
            output_dir: Some(out_dir.clone()),
            slice: None,
            warm_session: false,
            allow_workbook_writes: true,
            allow_disk_exports: true,
            timeout_ms: Some(15_000),
            max_memory_bytes: Some(256 * 1024 * 1024),
        };

        let outcome = backend
            .execute(req, &host, &cancel, &mut |_| {})
            .expect("os python exec");
        assert!(outcome.ok, "os python failed: {:?}", outcome.error);
        assert_eq!(outcome.value["total"], json!(2000.0_f64));
        assert_eq!(outcome.value["has_secret"], json!(false));
        assert_eq!(outcome.value["has_userprofile"], json!(false));
        assert_eq!(outcome.value["py_utf8"], json!("1"));
        assert!(outcome.stdout.contains("ospy-ok 2000.0"));
        assert_eq!(outcome.exported_files.len(), 1);
        assert!(out_dir.join("summary.xlsx").is_file());
        assert_eq!(outcome.extra_metadata["isolation"]["job_object_applied"], json!(true));
        assert_eq!(
            outcome.extra_metadata["isolation"]["ui_restrictions_applied"],
            json!(true)
        );
        assert_eq!(
            outcome.extra_metadata["isolation"]["isolated_cwd_used"],
            json!(true)
        );
        let rt_applied = outcome.extra_metadata["isolation"]["restricted_token_applied"]
            .as_bool()
            .unwrap_or(false);
        let rt_reason = outcome.extra_metadata["isolation"]["restricted_token_fallback_reason"]
            .as_str();
        assert!(
            rt_applied || rt_reason.is_some_and(|s| !s.is_empty()),
            "isolation diagnostics must report either restricted_token_applied=true or explicit fallback reason"
        );
        let patch_box = outcome.staged_patch.expect("staged workbook patch");
        let receipt = host
            .commit_staged_sandbox_patch(patch_box, None, &cancel)
            .expect("commit patch");
        assert_eq!(receipt.stats.cells_written, 2);

        // 2. Verify read-only policy blocks workbook mutation cleanly in OS Python.
        let ro_req = CodeExecRequest {
            expected_revision: Some(host.current_revision().unwrap()),
            code: "wb_set_cell(5, 1, 'nope', sheet='Ledger')".to_owned(),
            summary: "os python read-only guard".to_owned(),
            backend: SandboxBackendKind::OsPython,
            mounts: Vec::new(),
            output_dir: None,
            slice: None,
            warm_session: false,
            allow_workbook_writes: false,
            allow_disk_exports: false,
            timeout_ms: Some(15_000),
            max_memory_bytes: Some(256 * 1024 * 1024),
        };
        let ro_out = backend
            .execute(ro_req, &host, &cancel, &mut |_| {})
            .expect("ro exec");
        assert!(!ro_out.ok);
        assert_eq!(ro_out.error_code.as_deref(), Some("script_error"));
        assert!(ro_out.staged_patch.is_none());

        // 3. Verify internalized SliceSpec works end-to-end on OsPythonBackend.
        let slice_req = CodeExecRequest {
            expected_revision: Some(host.current_revision().unwrap()),
            code: "edits = [{'row': i + 5, 'col': 1, 'value': f'ospy-{i}'} for i in range(batch_start, batch_end)]\nwb_set_cells(edits, sheet='Ledger')\n{'end': batch_end}".to_owned(),
            summary: "os python slice".to_owned(),
            backend: SandboxBackendKind::OsPython,
            mounts: Vec::new(),
            output_dir: None,
            slice: Some(crate::ai_runtime::traits::SliceSpec {
                total: 4,
                batch_size: 2,
                mode: crate::ai_runtime::traits::SliceMode::Workbook,
                unit: Some("rows".to_owned()),
                bytes_per_item: 0,
            }),
            warm_session: false,
            allow_workbook_writes: true,
            allow_disk_exports: false,
            timeout_ms: Some(15_000),
            max_memory_bytes: Some(256 * 1024 * 1024),
        };
        let slice_out = backend
            .execute(slice_req, &host, &cancel, &mut |_| {})
            .expect("os python slice exec");
        assert!(slice_out.ok, "os python slice failed: {:?}", slice_out.error);
        let slice_rep = slice_out.slice_report.expect("slice_report");
        assert_eq!(slice_rep["completed"], json!(4));
        assert_eq!(slice_rep["cells_written"], json!(4));

        // 4. Verify instant cancellation terminates infinite loop via Job Object with zero hang.
        let cancel_loop = CancelToken::new();
        let killer = cancel_loop.clone();
        let killer_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(250));
            killer.cancel();
        });
        let loop_req = CodeExecRequest {
            expected_revision: Some(host.current_revision().unwrap()),
            code: "x = 0\nwhile True:\n    x += 1\n".to_owned(),
            summary: "cancel infinite loop".to_owned(),
            backend: SandboxBackendKind::OsPython,
            mounts: Vec::new(),
            output_dir: None,
            slice: None,
            warm_session: false,
            allow_workbook_writes: false,
            allow_disk_exports: false,
            timeout_ms: Some(30_000),
            max_memory_bytes: Some(128 * 1024 * 1024),
        };
        let started = Instant::now();
        let loop_out = backend
            .execute(loop_req, &host, &cancel_loop, &mut |_| {})
            .expect("cancelled outcome");
        let _ = killer_thread.join();
        assert!(!loop_out.ok);
        assert_eq!(loop_out.error_code.as_deref(), Some("cancelled"));
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "cancellation took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn windows_job_object_guard_creates_and_terminates_cleanly() {
        let guard = OsPythonJobGuard::create(128 * 1024 * 1024, 2).expect("create job object");
        guard.terminate();
        assert!(!guard.is_oom_violated());
    }

    #[test]
    fn os_python_mount_sanitization_never_leaks_host_paths() {
        let env = TestEnv::new("os-python-mount");
        let input_dir = env.path("secret_folder_xyz");
        fs::create_dir_all(&input_dir).unwrap();
        fs::write(input_dir.join("note.txt"), "hello").unwrap();

        let att = AttachmentRef {
            virtual_path: "/input".to_owned(),
            host_path: input_dir.clone(),
            is_dir: true,
        };
        let specs = mount_specs_from_attachments(&[att]);
        let mounts = ReadOnlyMounts::from_specs(&specs).unwrap();
        let scrubbed = mounts.sanitize_error(&format!(
            "failed to open {}",
            input_dir.join("note.txt").display()
        ));
        assert!(!scrubbed.contains("secret_folder_xyz"), "leaked: {scrubbed}");
    }

    #[test]
    fn os_python_capabilities_and_scrubber_never_leak_host_paths() {
        let env = TestEnv::new("os-python-scrub");
        let fake_py_root = env.path(r"Users\secret_alice\Python312");
        let fake_py_exe = fake_py_root.join("python.exe");
        let iso_dir = env.path("iso_work_999");
        let out_dir = env.path("export_vault_777");
        fs::create_dir_all(&fake_py_root).unwrap();
        fs::create_dir_all(&iso_dir).unwrap();
        fs::create_dir_all(&out_dir).unwrap();
        fs::write(&fake_py_exe, b"stub").unwrap();

        // 1. capabilities_summary MUST NOT leak runtime.executable or username.
        let backend = OsPythonBackend::from_detected(
            OsPythonConfig::default(),
            Some(DetectedPythonRuntime {
                executable: fake_py_exe.clone(),
                version: "3.12.4".to_owned(),
                source: "configured".to_owned(),
            }),
        );
        let caps = backend.capabilities_summary();
        assert!(caps.contains("3.12.4"), "caps={caps}");
        assert!(caps.contains("configured"), "caps={caps}");
        assert!(
            !caps.contains("secret_alice") && !caps.contains("python.exe"),
            "capabilities_summary leaked host executable path: {caps}"
        );

        // 2. OsPythonHostScrubber scrubs isolated_dir, python exe/root, output_dir, and profile dirs
        //    across stdout/stderr/traceback strings and nested JSON values.
        let mounts = ReadOnlyMounts::from_specs(&[]).unwrap();
        let scrubber = OsPythonHostScrubber::new(&mounts, &iso_dir, &fake_py_exe, Some(&out_dir));
        let raw_tb = format!(
            "Traceback:\n  File \"{}\\Lib\\json\\__init__.py\", line 1\n  exe={}\n  tmp={}\n  out={}",
            fake_py_root.display(),
            fake_py_exe.display(),
            iso_dir.join("scratch.py").display(),
            out_dir.join("r.xlsx").display().to_string().replace('\\', "/"),
        );
        let scrubbed_tb = scrubber.scrub_str(&raw_tb);
        for secret in ["secret_alice", "iso_work_999", "export_vault_777", "python.exe"] {
            assert!(
                !scrubbed_tb.contains(secret),
                "scrubber leaked `{secret}` in traceback: {scrubbed_tb}"
            );
        }
        assert!(scrubbed_tb.contains("<python_root>"));
        assert!(scrubbed_tb.contains("/sandbox_tmp"));
        assert!(scrubbed_tb.contains("/output"));

        let mut val = json!({
            "path": fake_py_exe.to_string_lossy(),
            "nested": [iso_dir.to_string_lossy(), out_dir.to_string_lossy()]
        });
        scrubber.scrub_json(&mut val);
        let val_str = val.to_string();
        for secret in ["secret_alice", "iso_work_999", "export_vault_777"] {
            assert!(
                !val_str.contains(secret),
                "scrubber leaked `{secret}` in JSON value: {val_str}"
            );
        }
    }

    #[test]
    fn os_python_default_config_blocks_child_processes_and_fails_closed_without_fallback() {
        let cfg = OsPythonConfig::default();
        assert_eq!(cfg.max_active_processes, 1);

        #[cfg(all(windows, target_pointer_width = "64"))]
        {
            assert_eq!(std::mem::size_of::<TrusteeW>(), 32);
            assert_eq!(std::mem::size_of::<ExplicitAccessW>(), 48);
            assert_eq!(std::mem::size_of::<SecurityCapabilities>(), 24);
        }

        // Invalid AppContainer profile name must fail closed with APP_CONTAINER_UNAVAILABLE_PREFIX
        // and NEVER fall back to launching an unrestricted python process.
        #[cfg(windows)]
        {
            let env = TestEnv::new("os-python-fail-closed");
            let iso_dir = env.path("iso");
            fs::create_dir_all(&iso_dir).unwrap();
            let job = Arc::new(OsPythonJobGuard::create(128 * 1024 * 1024, 1).unwrap());
            let scrubbed = build_scrubbed_env(&current_parent_env(), &iso_dir);
            let err = match spawn_with_app_container_profile(
                "invalid\\app/container:profile*name?",
                Path::new(r"C:\Windows\System32\cmd.exe"),
                &["/C", "echo", "should-never-run"],
                &iso_dir,
                &scrubbed,
                job,
                128 * 1024 * 1024,
                1,
            ) {
                Ok(_) => panic!("invalid AppContainer profile must fail closed"),
                Err(e) => e,
            };
            assert!(
                is_app_container_unavailable_error(&err),
                "expected AppContainer unavailable prefix, got: {err}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn os_python_acl_check_recognizes_existing_app_container_access() {
        let sid = "S-1-15-2-1-2-3";
        // `C:\Program Files` style ACL and a folder CELLAN already granted.
        assert!(sddl_grants_inheritable_rx(
            "D:AI(A;ID;0x1200a9;;;AC)(A;OICIIOID;GXGR;;;AC)",
            sid
        ));
        assert!(sddl_grants_inheritable_rx(
            &format!("D:(A;OICI;0x1200a9;;;{sid})(A;OICI;FA;;;SY)"),
            sid
        ));
        // No inheritance, a deny entry, or another account must not count.
        assert!(!sddl_grants_inheritable_rx("D:(A;;0x1200a9;;;AC)", sid));
        assert!(!sddl_grants_inheritable_rx("D:(D;OICI;FA;;;AC)", sid));
        assert!(!sddl_grants_inheritable_rx("D:(A;OICI;FA;;;SY)", sid));
    }

    #[test]
    fn os_python_sandbox_imports_installed_data_libraries_but_blocks_direct_ctypes_and_registry() {
        let _env = TestEnv::new("os-python-data-libs");
        let backend = OsPythonBackend::new(OsPythonConfig::default());
        if !backend.is_available() {
            return;
        }
        let host = SimpleHost::new();
        let code = r#"
import importlib.util
out = {}
for name in ("numpy", "pandas", "openpyxl"):
    if importlib.util.find_spec(name) is None:
        continue
    try:
        __import__(name)
        out[name] = "ok"
    except BaseException as exc:
        out[name] = f"{type(exc).__name__}: {exc}"

import ctypes
import winreg

def blocked(fn):
    try:
        fn()
        return "ALLOWED"
    except PermissionError:
        return "BLOCKED"

{
    "libs": out,
    "dlopen": blocked(lambda: ctypes.WinDLL("user32.dll")),
    "dlsym": blocked(lambda: ctypes.windll.kernel32.GetTickCount),
    "registry": blocked(lambda: winreg.OpenKey(winreg.HKEY_CURRENT_USER, "Software")),
}
"#;
        let req = CodeExecRequest {
            expected_revision: Some(host.current_revision().unwrap()),
            code: code.to_owned(),
            summary: "data library import check".to_owned(),
            backend: SandboxBackendKind::OsPython,
            mounts: Vec::new(),
            output_dir: None,
            slice: None,
            warm_session: false,
            allow_workbook_writes: false,
            allow_disk_exports: false,
            timeout_ms: Some(90_000),
            max_memory_bytes: Some(1024 * 1024 * 1024),
        };
        let out = backend
            .execute(req, &host, &CancelToken::new(), &mut |_| {})
            .expect("sandboxed python execution");
        assert!(out.ok, "script unexpectedly failed: {:?}", out.error);
        for (name, status) in out.value["libs"].as_object().unwrap() {
            assert_eq!(status, "ok", "installed library `{name}` must import in the sandbox");
        }
        for key in ["dlopen", "dlsym", "registry"] {
            assert_eq!(out.value[key], json!("BLOCKED"), "{key}: {}", out.value);
        }
    }

    #[test]
    fn os_python_app_container_and_audit_hook_block_network_subprocess_ctypes_and_host_reads() {
        let env = TestEnv::new("os-python-sec-sandbox");
        let backend = OsPythonBackend::new(OsPythonConfig::default());
        if !backend.is_available() {
            return;
        }
        let secret_file = env.path("host_secret_outside_sandbox.txt");
        fs::write(&secret_file, "TOP_SECRET_CREDENTIAL_42").unwrap();
        let secret_literal = serde_json::to_string(&secret_file.to_string_lossy()).unwrap();

        let host = SimpleHost::new();
        let cancel = CancelToken::new();

        // Probe every blocked capability inside one isolated AppContainer run while verifying
        // normal arithmetic, isolated_dir scratch I/O, and WorkbookBridge IPC still work.
        let code = format!(
            r#"
import json
import math
import os
import socket
import subprocess

results = {{}}

def check_blocked(name, fn):
    try:
        fn()
        results[name] = "ALLOWED"
    except PermissionError:
        results[name] = "BLOCKED_PERM"
    except OSError:
        results[name] = "BLOCKED_OS"
    except Exception as exc:
        ctx = getattr(exc, "__context__", None) or getattr(exc, "__cause__", None)
        if isinstance(ctx, PermissionError):
            results[name] = "BLOCKED_WRAPPED_PERM"
        else:
            results[name] = f"UNEXPECTED:{{type(exc).__name__}}:{{exc}}"

check_blocked("socket", lambda: socket.socket(socket.AF_INET, socket.SOCK_STREAM))
check_blocked("subprocess", lambda: subprocess.Popen(["cmd.exe", "/c", "echo", "hi"]))
check_blocked("os_system", lambda: os.system("echo hi"))

def try_ctypes():
    import ctypes
    ctypes.WinDLL("kernel32.dll")

check_blocked("ctypes", try_ctypes)
check_blocked("host_read", lambda: open({secret_literal}, "r").read())

# Legitimate scratch file inside isolated_dir + math + WorkbookBridge IPC must still work.
with open("scratch_ok.txt", "w", encoding="utf-8") as f:
    f.write("ok")
with open("scratch_ok.txt", "r", encoding="utf-8") as f:
    scratch_back = f.read()

sheets = wb_sheets()
{{
    "results": results,
    "scratch": scratch_back,
    "math": int(math.sqrt(144)),
    "sheets": sheets,
}}
"#
        );

        let req = CodeExecRequest {
            expected_revision: Some(host.current_revision().unwrap()),
            code,
            summary: "audit hook and appcontainer security check".to_owned(),
            backend: SandboxBackendKind::OsPython,
            mounts: Vec::new(),
            output_dir: None,
            slice: None,
            warm_session: false,
            allow_workbook_writes: false,
            allow_disk_exports: false,
            timeout_ms: Some(15_000),
            max_memory_bytes: Some(256 * 1024 * 1024),
        };

        let out = backend
            .execute(req, &host, &cancel, &mut |_| {})
            .expect("appcontainer python execution");
        assert!(out.ok, "script unexpectedly failed: {:?}", out.error);
        assert_eq!(out.value["math"], json!(12));
        assert_eq!(out.value["scratch"], json!("ok"));
        assert_eq!(out.value["sheets"]["sheets"], json!(["Ledger"]));
        for key in ["socket", "subprocess", "os_system", "ctypes", "host_read"] {
            let status = out.value["results"][key].as_str().unwrap_or("MISSING");
            assert!(
                status.starts_with("BLOCKED_"),
                "security check `{key}` was NOT blocked: status={status}, full={}",
                out.value
            );
        }
        assert_eq!(
            out.extra_metadata["isolation"]["app_container_applied"],
            json!(true)
        );
        assert_eq!(
            out.extra_metadata["isolation"]["audit_hook_installed"],
            json!(true)
        );
        assert_eq!(
            out.extra_metadata["isolation"]["active_process_limit"],
            json!(1)
        );
    }
}
