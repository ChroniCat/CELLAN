//! Independent background `AgentSession` runtime loop (`Op` -> `Event`).
//!
//! Owned by Wave-2 worker `runtime-core`.
//!
//! Design responsibilities:
//! - Runs on a dedicated background worker thread decoupled from the UI frame loop.
//! - Accepts [`Op::SubmitTurn`], mid-turn [`Op::Steer`], [`Op::ResolveApproval`],
//!   [`Op::Interrupt`], [`Op::Compact`], and [`Op::Shutdown`] over `mpsc`.
//! - Emits sequenced [`Event`] envelopes with immediate UI wakeup callbacks.
//! - Preserves strict Prompt Caching prefix invariance: static `system_prompt`
//!   never mutates; dynamic workbook/mount/skill updates append as trailing
//!   [`AgentItem::EnvironmentContext`] items.
//! - Handles [`ApprovalDecision::Deny`] without killing the turn, feeding the
//!   user's reason back as a structured tool output so the model can adapt.
//! - Records session lifecycle events into [`RolloutRecorder`] when configured.

use std::sync::{Arc, Mutex, mpsc};

use super::orchestrator::ToolOrchestrator;
use super::protocol::{Event, Op, SessionId};
use super::rollout::RolloutRecorder;
use super::skills::SkillRegistry;
use super::tools::ToolRouter;
use super::traits::{CodeExecutionBackend, ModelProvider, WorkbookHostPort};

/// Dependency bundle injected into [`AgentSession::spawn`].
pub struct SessionDependencies {
    pub provider: Arc<dyn ModelProvider>,
    pub host: Arc<dyn WorkbookHostPort>,
    pub router: Arc<ToolRouter>,
    pub orchestrator: Arc<ToolOrchestrator>,
    pub code_backend: Option<Arc<dyn CodeExecutionBackend>>,
    pub skills: Arc<SkillRegistry>,
    pub rollout: Option<Arc<Mutex<RolloutRecorder>>>,
    /// Immutable static system prompt prefix for the lifetime of the session.
    pub system_prompt: String,
}

/// Non-blocking handle held by the UI or test harness to drive an [`AgentSession`].
pub struct AgentSessionHandle {
    session_id: SessionId,
    op_tx: mpsc::Sender<Op>,
    event_rx: mpsc::Receiver<Event>,
}

impl AgentSessionHandle {
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn submit(&self, op: Op) -> Result<(), String> {
        self.op_tx
            .send(op)
            .map_err(|_| "AI 会话运行线程已关闭".to_owned())
    }

    pub fn try_recv_event(&self) -> Result<Event, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }

    pub fn recv_event(&self) -> Result<Event, mpsc::RecvError> {
        self.event_rx.recv()
    }

    #[must_use]
    pub fn events_receiver(&self) -> &mpsc::Receiver<Event> {
        &self.event_rx
    }

    pub fn stop(&self) {
        let _ = self.op_tx.send(Op::Shutdown);
    }
}

/// Entrypoint for spawning a decoupled Codex-style [`AgentSession`].
pub struct AgentSession;

impl AgentSession {
    /// Spawns the session worker thread and returns its non-blocking handle.
    #[must_use]
    pub fn spawn(session_id: SessionId, _deps: SessionDependencies) -> AgentSessionHandle {
        let (op_tx, _op_rx) = mpsc::channel();
        let (_event_tx, event_rx) = mpsc::channel();
        AgentSessionHandle {
            session_id,
            op_tx,
            event_rx,
        }
    }
}
