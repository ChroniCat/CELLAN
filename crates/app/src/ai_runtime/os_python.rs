//! Optional Windows OS-sandboxed local Python execution backend
//! (`OsPythonBackend`), using Windows Restricted Token + Job Object isolation.
//!
//! Owned by Wave-2 worker `sandbox-mcp`.
//!
//! Security model (opt-in, always requires approval unless `ApprovalPolicy::Never`):
//! - Discovers a vetted local `python.exe` (or user-configured interpreter path).
//! - Spawns with `CREATE_NO_WINDOW`, stripped environment, a Windows Job Object
//!   (`JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, commit memory ceiling, process cap),
//!   and a Windows Restricted Token (`CreateRestrictedToken` with
//!   `DISABLE_MAX_PRIVILEGE` + low-integrity/minimal privileges) via `windows-sys`.
//! - Stages read-only input snapshots / virtual paths and enforces create-only
//!   output staging so existing user files can never be overwritten or deleted.
//! - Degrades gracefully (`is_available() == false`) when no interpreter is found.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::traits::{
    CancelToken, CodeExecOutcome, CodeExecRequest, CodeExecutionBackend, SandboxBackendKind,
    SandboxProgressEvent, WorkbookHostPort,
};

/// Configuration for [`OsPythonBackend`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsPythonConfig {
    /// Explicit `python.exe` path; when `None`, probes `PATH` / standard Windows installs.
    pub python_exe: Option<PathBuf>,
    /// Hard OS Job Object process commit limit in bytes (default: 512 MiB).
    pub max_memory_bytes: usize,
    /// Hard wall-clock timeout in milliseconds (default: 120s).
    pub wall_timeout_ms: u64,
    /// Maximum child processes allowed inside the Job Object (default: 4).
    pub max_active_processes: u32,
}

impl Default for OsPythonConfig {
    fn default() -> Self {
        Self {
            python_exe: None,
            max_memory_bytes: 512 * 1024 * 1024,
            wall_timeout_ms: 120_000,
            max_active_processes: 4,
        }
    }
}

/// Optional Windows OS-sandboxed Python backend implementing [`CodeExecutionBackend`].
#[derive(Clone, Debug)]
pub struct OsPythonBackend {
    config: OsPythonConfig,
    detected_exe: Option<PathBuf>,
}

impl OsPythonBackend {
    #[must_use]
    pub fn new(config: OsPythonConfig) -> Self {
        let detected_exe = config.python_exe.clone();
        Self {
            config,
            detected_exe,
        }
    }

    #[must_use]
    pub fn config(&self) -> &OsPythonConfig {
        &self.config
    }

    #[must_use]
    pub fn detected_executable(&self) -> Option<&PathBuf> {
        self.detected_exe.as_ref()
    }
}

impl CodeExecutionBackend for OsPythonBackend {
    fn kind(&self) -> SandboxBackendKind {
        SandboxBackendKind::OsPython
    }

    fn is_available(&self) -> bool {
        self.detected_exe
            .as_ref()
            .is_some_and(|path| path.is_file())
    }

    fn capabilities_summary(&self) -> String {
        match &self.detected_exe {
            Some(path) => format!("Windows OS-sandboxed Python ({})", path.display()),
            None => "Windows OS-sandboxed Python (unavailable)".to_owned(),
        }
    }

    fn preflight(&self, _code: &str) -> Result<(), String> {
        if !self.is_available() {
            return Err("未配置或未找到可用的本机 Python 解释器".to_owned());
        }
        Ok(())
    }

    fn execute(
        &self,
        _req: CodeExecRequest,
        _host: &dyn WorkbookHostPort,
        _cancel: &CancelToken,
        _on_progress: &mut dyn FnMut(SandboxProgressEvent),
    ) -> Result<CodeExecOutcome, String> {
        Err("OsPythonBackend::execute scaffold stub".to_owned())
    }

    fn reset_session(&self) {}
}
