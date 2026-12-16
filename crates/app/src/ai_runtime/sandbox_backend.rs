//! Built-in `MontyBackend` (wrapping CELLAN's subprocess-isolated `ai_sandbox`)
//! and `CompositeCodeBackend` router with internalized batch/slice execution.
//!
//! Owned by Wave-2 worker `sandbox-mcp`.
//!
//! Design responsibilities:
//! - Wraps `crate::ai_sandbox::SandboxSession` + `WorkbookBridge` +
//!   `StagedWorkbookPatch` behind [`CodeExecutionBackend`].
//! - Internalizes multi-slice execution (`CodeExecRequest::slice: Option<SliceSpec>`):
//!   runs each `[batch_start, batch_end)` slice sequentially with automatic
//!   progress events, per-slice workbook commit via [`WorkbookHostPort`],
//!   cancellation checks, and structured partial-effect reporting—eliminating
//!   model-facing `batch_id`/`batch_index` bookkeeping boilerplate.
//! - Routes `SandboxBackendKind::OsPython` to optional [`super::os_python::OsPythonBackend`]
//!   when enabled and available.

use std::sync::Arc;

use super::os_python::OsPythonBackend;
use super::traits::{
    CancelToken, CodeExecOutcome, CodeExecRequest, CodeExecutionBackend, SandboxBackendKind,
    SandboxProgressEvent, WorkbookHostPort,
};

/// Default built-in Python execution backend powered by CELLAN's `monty` worker.
#[derive(Default)]
pub struct MontyBackend;

impl MontyBackend {
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl CodeExecutionBackend for MontyBackend {
    fn kind(&self) -> SandboxBackendKind {
        SandboxBackendKind::Monty
    }

    fn is_available(&self) -> bool {
        true
    }

    fn capabilities_summary(&self) -> String {
        "Monty 1.7.0 subprocess-isolated Python sandbox".to_owned()
    }

    fn preflight(&self, _code: &str) -> Result<(), String> {
        Ok(())
    }

    fn execute(
        &self,
        _req: CodeExecRequest,
        _host: &dyn WorkbookHostPort,
        _cancel: &CancelToken,
        _on_progress: &mut dyn FnMut(SandboxProgressEvent),
    ) -> Result<CodeExecOutcome, String> {
        Err("MontyBackend::execute scaffold stub".to_owned())
    }

    fn reset_session(&self) {}
}

/// Composite backend dispatching between built-in [`MontyBackend`] and optional
/// Windows OS-sandboxed [`OsPythonBackend`].
pub struct CompositeCodeBackend {
    monty: Arc<MontyBackend>,
    os_python: Option<Arc<OsPythonBackend>>,
}

impl CompositeCodeBackend {
    #[must_use]
    pub fn new(monty: Arc<MontyBackend>, os_python: Option<Arc<OsPythonBackend>>) -> Self {
        Self { monty, os_python }
    }
}

impl CodeExecutionBackend for CompositeCodeBackend {
    fn kind(&self) -> SandboxBackendKind {
        SandboxBackendKind::Monty
    }

    fn is_available(&self) -> bool {
        self.monty.is_available()
    }

    fn capabilities_summary(&self) -> String {
        let mut summary = self.monty.capabilities_summary();
        if let Some(os_py) = &self.os_python
            && os_py.is_available()
        {
            summary.push_str("; ");
            summary.push_str(&os_py.capabilities_summary());
        }
        summary
    }

    fn preflight(&self, code: &str) -> Result<(), String> {
        self.monty.preflight(code)
    }

    fn execute(
        &self,
        req: CodeExecRequest,
        host: &dyn WorkbookHostPort,
        cancel: &CancelToken,
        on_progress: &mut dyn FnMut(SandboxProgressEvent),
    ) -> Result<CodeExecOutcome, String> {
        match req.backend {
            SandboxBackendKind::Monty => self.monty.execute(req, host, cancel, on_progress),
            SandboxBackendKind::OsPython => match &self.os_python {
                Some(os_py) if os_py.is_available() => {
                    os_py.execute(req, host, cancel, on_progress)
                }
                _ => Err("未启用或未检测到可用的本机隔离 Python 运行时".to_owned()),
            },
        }
    }

    fn reset_session(&self) {
        self.monty.reset_session();
        if let Some(os_py) = &self.os_python {
            os_py.reset_session();
        }
    }
}
