//! Independent background `AgentSession` runtime loop (`Op` -> `Event`).
//!
//! Owned by Wave-2 worker `runtime-core`.
//!
//! Design responsibilities:
//! - Runs on dedicated background threads (`std::thread` + `mpsc`, zero extra
//!   crates) completely decoupled from the UI frame loop:
//!   - A lightweight control dispatcher thread handles immediate [`Op::Interrupt`],
//!     non-blocking mid-turn [`Op::Steer`], [`Op::ResolveApproval`], and
//!     [`Op::Shutdown`] even while the turn worker is blocked on HTTP SSE or
//!     tool execution.
//!   - A turn worker thread executes [`Op::SubmitTurn`] and [`Op::Compact`]
//!     sequentially against a single-owner [`SessionTranscript`].
//! - Emits sequenced [`Event`] envelopes with immediate UI wakeup callbacks.
//! - Preserves strict Prompt Caching prefix invariance: static `system_prompt`
//!   never mutates; dynamic workbook/mount/skill updates append as trailing
//!   [`AgentItem::EnvironmentContext`] items.
//! - Handles [`ApprovalDecision::Deny`] without killing the turn, feeding the
//!   user's reason back as a structured tool output so the model can adapt.
//! - Records session lifecycle events into [`RolloutRecorder`] when configured.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::context::{
    CompactionOptions, ContextManager, LoopCheckVerdict, PromptCacheGuard, SessionTranscript,
    TurnLoopGuard, hash_tool_observations,
};
use super::orchestrator::{ApprovalPrompter, ToolOrchestrator};
use super::protocol::{
    AgentItem, ApprovalDecision, ApprovalId, ApprovalRequest, AttachmentRef, CompactionMode,
    DeltaChannel, Event, EventMsg, ExportedFileRecord, ItemId, Op, ReasoningEffort,
    RolloutPayload, SessionId, TokenUsage, ToolSource, TurnConfig, TurnEndStatus, TurnId,
    UserInput, WireApi, now_unix_ms,
};
use super::rollout::{ResumedSessionState, RolloutRecorder};
use super::skills::SkillRegistry;
use super::tools::ToolRouter;
use super::traits::{
    CancelToken, CodeExecutionBackend, ModelProvider, ProviderEvent, ProviderRequest,
    ProviderToolCall, SandboxProgressEvent, ToolExecutionContext, ToolInvocation,
    WorkbookEnvSnapshot, WorkbookHostPort,
};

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
    op_tx: mpsc::Sender<(Op, CancelToken)>,
    latest: Mutex<CancelToken>,
    event_rx: mpsc::Receiver<Event>,
    threads: Mutex<Option<(JoinHandle<()>, JoinHandle<()>)>>,
    #[cfg(test)]
    control: Arc<SessionControlState>,
}

impl AgentSessionHandle {
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn submit(&self, op: Op) -> Result<(), String> {
        let mut latest = self.latest.lock().unwrap_or_else(|e| e.into_inner());
        match &op {
            Op::SubmitTurn { config, .. } => {
                *latest = CancelToken::new();
                latest.update_policy(config.approval_policy);
            }
            Op::RetryTurn { config, .. } => {
                *latest = latest.next_attempt();
                latest.update_policy(config.approval_policy);
            }
            Op::Interrupt | Op::Shutdown => latest.request_stop(),
            _ => {}
        }
        self.op_tx
            .send((op, latest.clone()))
            .map_err(|_| "AI 会话运行线程已关闭".to_owned())
    }

    pub(crate) fn current_attempt(&self) -> CancelToken {
        self.latest.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn try_recv_event(&self) -> Result<Event, mpsc::TryRecvError> {
        self.event_rx.try_recv()
    }

    pub fn recv_event(&self) -> Result<Event, mpsc::RecvError> {
        self.event_rx.recv()
    }

    pub fn recv_event_timeout(&self, timeout: Duration) -> Result<Event, mpsc::RecvTimeoutError> {
        self.event_rx.recv_timeout(timeout)
    }

    #[must_use]
    pub fn events_receiver(&self) -> &mpsc::Receiver<Event> {
        &self.event_rx
    }

    /// Requests graceful non-blocking teardown of the background session threads.
    pub fn stop(&self) {
        let _ = self.submit(Op::Shutdown);
    }

    /// Requests graceful teardown and blocks until worker threads flush and exit.
    pub fn stop_and_join(&self) {
        let _ = self.submit(Op::Shutdown);
        let handles = {
            let mut guard = self.threads.lock().unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some((dispatcher, worker)) = handles {
            let _ = dispatcher.join();
            let _ = worker.join();
        }
    }
}

impl Drop for AgentSessionHandle {
    fn drop(&mut self) {
        let _ = self.submit(Op::Shutdown);
    }
}

/// Entrypoint for spawning a decoupled Codex-style [`AgentSession`].
pub struct AgentSession;

impl AgentSession {
    /// Spawns the session worker threads and returns their non-blocking handle.
    #[must_use]
    pub fn spawn(session_id: SessionId, deps: SessionDependencies) -> AgentSessionHandle {
        Self::spawn_internal(session_id, SessionTranscript::new(), 1, deps)
    }

    /// Restores the recorded conversation. Prior approvals are audit records
    /// scoped to the old session, so the first mutation requires fresh policy checks.
    #[must_use]
    pub fn spawn_resumed(
        resumed: ResumedSessionState,
        deps: SessionDependencies,
    ) -> AgentSessionHandle {
        deps.orchestrator.approval_store().clear();
        let session_id = if resumed.session_id.is_empty() {
            format!("resumed-{}", now_unix_ms())
        } else {
            resumed.session_id
        };
        let next_turn_id = resumed.last_turn_id.saturating_add(1).max(1);
        Self::spawn_internal(session_id, resumed.transcript, next_turn_id, deps)
    }

    fn spawn_internal(
        session_id: SessionId,
        initial_transcript: SessionTranscript,
        initial_next_turn_id: TurnId,
        deps: SessionDependencies,
    ) -> AgentSessionHandle {
        let (op_tx, op_rx) = mpsc::channel::<(Op, CancelToken)>();
        let (event_tx, event_rx) = mpsc::channel::<Event>();
        let (worker_tx, worker_rx) = mpsc::channel::<(WorkerCmd, CancelToken)>();

        let emitter = Arc::new(EventEmitter::new(event_tx, Arc::clone(&deps.host)));
        let control = Arc::new(SessionControlState::new());

        let disp_control = Arc::clone(&control);
        let disp_emitter = Arc::clone(&emitter);
        let disp_worker_tx = worker_tx.clone();
        let disp_session_id = session_id.clone();

        let dispatcher = thread::Builder::new()
            .name(format!("cellan-ai-ctl-{disp_session_id}"))
            .spawn(move || {
                run_control_dispatcher(op_rx, disp_worker_tx, disp_control, disp_emitter);
            })
            .expect("spawn ai control dispatcher thread");

        let worker_session_id = session_id.clone();
        let worker_control = Arc::clone(&control);
        let worker_emitter = Arc::clone(&emitter);

        let worker = thread::Builder::new()
            .name(format!("cellan-ai-wrk-{worker_session_id}"))
            .spawn(move || {
                let mut runner = SessionWorker::new(
                    worker_session_id,
                    initial_transcript,
                    initial_next_turn_id,
                    deps,
                    worker_control,
                    worker_emitter,
                );
                runner.run(worker_rx);
            })
            .expect("spawn ai session worker thread");

        AgentSessionHandle {
            session_id,
            op_tx,
            latest: Mutex::new(CancelToken::new()),
            event_rx,
            threads: Mutex::new(Some((dispatcher, worker))),
            #[cfg(test)]
            control,
        }
    }
}

// ============================================================================
// Control Dispatcher & Shared Synchronization State
// ============================================================================

struct PendingSteer {
    attempt: u64,
    text: String,
    attachments: Vec<AttachmentRef>,
}

struct PendingApprovalWaiter {
    approval_id: ApprovalId,
    responder: mpsc::Sender<Result<ApprovalDecision, String>>,
}

#[cfg(test)]
struct SteerTestState {
    enqueued_count: u64,
    dispatch_delay: Duration,
}

#[cfg(test)]
struct SteerTestSync {
    state: Mutex<SteerTestState>,
    cvar: std::sync::Condvar,
}

#[cfg(test)]
impl SteerTestSync {
    fn new() -> Self {
        Self {
            state: Mutex::new(SteerTestState {
                enqueued_count: 0,
                dispatch_delay: Duration::ZERO,
            }),
            cvar: std::sync::Condvar::new(),
        }
    }
}

struct SessionControlState {
    active_cancel: Mutex<Option<CancelToken>>,
    pending_steers: Mutex<VecDeque<PendingSteer>>,
    pending_approval: Mutex<Option<PendingApprovalWaiter>>,
    stopping: AtomicBool,
    next_approval_id: AtomicU64,
    #[cfg(test)]
    steer_sync: SteerTestSync,
}

impl SessionControlState {
    fn new() -> Self {
        Self {
            active_cancel: Mutex::new(None),
            pending_steers: Mutex::new(VecDeque::new()),
            pending_approval: Mutex::new(None),
            stopping: AtomicBool::new(false),
            next_approval_id: AtomicU64::new(1),
            #[cfg(test)]
            steer_sync: SteerTestSync::new(),
        }
    }

    fn set_active_cancel(&self, token: Option<CancelToken>) {
        let mut guard = self
            .active_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *guard = token;
    }

    fn interrupt_active(&self, reason: &str) {
        let token = {
            let guard = self
                .active_cancel
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        if let Some(tok) = token {
            tok.cancel();
        }
        let waiter = {
            let mut guard = self
                .pending_approval
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.take()
        };
        if let Some(w) = waiter {
            let _ = w.responder.send(Err(reason.to_owned()));
        }
    }

    fn enqueue_steer(&self, steer: PendingSteer) {
        #[cfg(test)]
        {
            let delay = self
                .steer_sync
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .dispatch_delay;
            if !delay.is_zero() {
                thread::sleep(delay);
            }
        }
        let mut guard = self
            .pending_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.push_back(steer);
        drop(guard);
        #[cfg(test)]
        {
            let mut st = self
                .steer_sync
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            st.enqueued_count = st.enqueued_count.saturating_add(1);
            self.steer_sync.cvar.notify_all();
        }
    }

    fn has_pending_steers(&self, attempt: u64) -> bool {
        let guard = self
            .pending_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.iter().any(|s| s.attempt == attempt)
    }

    fn drain_steers(&self, attempt: u64) -> Vec<PendingSteer> {
        let mut guard = self
            .pending_steers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut current = Vec::new();
        while guard.front().is_some_and(|s| s.attempt <= attempt) {
            if let Some(steer) = guard.pop_front().filter(|s| s.attempt == attempt) {
                current.push(steer);
            }
        }
        current
    }

    fn resolve_approval(&self, approval_id: ApprovalId, decision: ApprovalDecision) -> bool {
        let mut guard = self
            .pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|waiter| waiter.approval_id == approval_id)
        {
            if let Some(waiter) = guard.take() {
                let _ = waiter.responder.send(Ok(decision));
                return true;
            }
        }
        false
    }

    fn clear_waiter_if_matches(&self, approval_id: ApprovalId) {
        let mut guard = self
            .pending_approval
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|waiter| waiter.approval_id == approval_id)
        {
            *guard = None;
        }
    }
}

#[cfg(test)]
impl AgentSessionHandle {
    fn steer_enqueued_count(&self) -> u64 {
        self.control
            .steer_sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .enqueued_count
    }

    fn set_steer_dispatch_delay_for_test(&self, delay: Duration) {
        let mut st = self
            .control
            .steer_sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        st.dispatch_delay = delay;
    }

    fn wait_for_steer_enqueued(&self, target_count: u64, timeout: Duration) -> bool {
        let mut st = self
            .control
            .steer_sync
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        while st.enqueued_count < target_count {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (next, res) = self
                .control
                .steer_sync
                .cvar
                .wait_timeout(st, rem)
                .unwrap_or_else(|e| e.into_inner());
            st = next;
            if res.timed_out() && st.enqueued_count < target_count {
                return false;
            }
        }
        true
    }
}

enum WorkerCmd {
    SubmitTurn {
        turn_id: Option<TurnId>,
        input: UserInput,
        config: TurnConfig,
    },
    RetryTurn {
        config: TurnConfig,
        refresh_reason: Option<String>,
    },
    Compact {
        instructions: Option<String>,
    },
    Stop,
}

fn run_control_dispatcher(
    op_rx: mpsc::Receiver<(Op, CancelToken)>,
    worker_tx: mpsc::Sender<(WorkerCmd, CancelToken)>,
    control: Arc<SessionControlState>,
    emitter: Arc<EventEmitter>,
) {
    while let Ok((op, attempt)) = op_rx.recv() {
        match op {
            Op::SubmitTurn {
                turn_id,
                input,
                config,
            } => {
                if control.stopping.load(Ordering::Acquire) {
                    continue;
                }
                let _ = worker_tx.send((WorkerCmd::SubmitTurn {
                    turn_id,
                    input,
                    config,
                }, attempt));
            }
            Op::RetryTurn { config, refresh_reason } => {
                if control.stopping.load(Ordering::Acquire) {
                    continue;
                }
                let _ = worker_tx.send((WorkerCmd::RetryTurn { config, refresh_reason }, attempt));
            }
            Op::Steer { text, attachments } => {
                if !text.trim().is_empty() || !attachments.is_empty() {
                    if !attempt.is_cancelled() {
                        control.enqueue_steer(PendingSteer { attempt: attempt.attempt(), text, attachments });
                    }
                }
            }
            Op::ResolveApproval {
                approval_id,
                decision,
            } => {
                if !control.resolve_approval(approval_id, decision) {
                    emitter.emit(
                        None,
                        EventMsg::Warning {
                            message: format!("收到过期的审批结果（approval_id={approval_id}），已忽略"),
                            code: Some("stale_approval".to_owned()),
                        },
                    );
                }
            }
            Op::Interrupt => {
                attempt.cancel();
                if emitter.attempt.load(Ordering::Acquire) == attempt.attempt() {
                    control.interrupt_active("已停止生成");
                }
            }
            Op::Compact { instructions } => {
                if !control.stopping.load(Ordering::Acquire) {
                    let _ = worker_tx.send((WorkerCmd::Compact { instructions }, attempt));
                }
            }
            Op::Shutdown => {
                control.stopping.store(true, Ordering::Release);
                control.interrupt_active("AI 会话正在关闭");
                let _ = worker_tx.send((WorkerCmd::Stop, CancelToken::new()));
                break;
            }
        }
    }
    // Channel closed (handle dropped without explicit Shutdown).
    if !control.stopping.swap(true, Ordering::AcqRel) {
        control.interrupt_active("AI 会话句柄已释放");
        let _ = worker_tx.send((WorkerCmd::Stop, CancelToken::new()));
    }
}

// ============================================================================
// Thread-Safe Event Emitter & Approval Prompter
// ============================================================================

struct EventEmitter {
    attempt: AtomicU64,
    next_seq: AtomicU64,
    tx: mpsc::Sender<Event>,
    host: Arc<dyn WorkbookHostPort>,
}

impl EventEmitter {
    fn new(tx: mpsc::Sender<Event>, host: Arc<dyn WorkbookHostPort>) -> Self {
        Self {
            attempt: AtomicU64::new(0),
            next_seq: AtomicU64::new(1),
            tx,
            host,
        }
    }

    fn emit(&self, turn_id: Option<TurnId>, msg: EventMsg) {
        let seq = self.next_seq.fetch_add(1, Ordering::Relaxed);
        let _ = self.tx.send(Event {
            attempt: self.attempt.load(Ordering::Acquire),
            seq,
            turn_id,
            timestamp_ms: now_unix_ms(),
            msg,
        });
        self.host.notify_ui_wake();
    }
}

struct SessionApprovalPrompter<'a> {
    turn_id: TurnId,
    committed_undo_ids: &'a [u64],
    cancel: &'a CancelToken,
    control: &'a SessionControlState,
    emitter: &'a EventEmitter,
    rollout: Option<&'a Arc<Mutex<RolloutRecorder>>>,
}

impl ApprovalPrompter for SessionApprovalPrompter<'_> {
    fn next_approval_id(&self) -> ApprovalId {
        self.control
            .next_approval_id
            .fetch_add(1, Ordering::Relaxed)
    }

    fn request_approval(&self, request: ApprovalRequest) -> Result<ApprovalDecision, String> {
        if self.cancel.is_cancelled() {
            return Err("已停止生成".to_owned());
        }
        if self.control.stopping.load(Ordering::Acquire) {
            return Err("AI 会话正在关闭".to_owned());
        }

        let approval_id = request.approval_id;
        let call_id = request.call_id.clone();
        let tool_name = request.tool_name.clone();
        let risk = request.risk;
        let has_preview = request.preview.is_some();

        let (resp_tx, resp_rx) = mpsc::channel::<Result<ApprovalDecision, String>>();
        {
            let mut guard = self
                .control
                .pending_approval
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *guard = Some(PendingApprovalWaiter {
                approval_id,
                responder: resp_tx,
            });
        }

        // Re-check after registering waiter so a concurrent Interrupt never races past.
        if self.cancel.is_cancelled() || self.control.stopping.load(Ordering::Acquire) {
            self.control.clear_waiter_if_matches(approval_id);
            return Err("已停止生成".to_owned());
        }

        if let Some(preview) = request.preview.clone() {
            self.emitter.emit(
                Some(self.turn_id),
                EventMsg::TurnDiffUpdated {
                    turn_id: self.turn_id,
                    preview: Some(preview),
                    committed_undo_ids: self.committed_undo_ids.to_vec(),
                },
            );
        }

        self.emitter.emit(
            Some(self.turn_id),
            EventMsg::ApprovalRequested { request },
        );

        let received = resp_rx
            .recv()
            .unwrap_or_else(|_| Err("审批通道已关闭".to_owned()));
        self.control.clear_waiter_if_matches(approval_id);

        match received {
            Ok(decision) => {
                self.emitter.emit(
                    Some(self.turn_id),
                    EventMsg::ApprovalResolved {
                        turn_id: self.turn_id,
                        approval_id,
                        call_id,
                        tool_name: tool_name.clone(),
                        decision: decision.clone(),
                    },
                );
                if matches!(decision, ApprovalDecision::Deny { .. }) && has_preview {
                    self.emitter.emit(
                        Some(self.turn_id),
                        EventMsg::TurnDiffUpdated {
                            turn_id: self.turn_id,
                            preview: None,
                            committed_undo_ids: self.committed_undo_ids.to_vec(),
                        },
                    );
                }
                if let Some(rollout) = self.rollout {
                    record_rollout_entry(
                        rollout,
                        RolloutPayload::Approval {
                            approval_id,
                            tool_name,
                            risk,
                            decision: decision.clone(),
                        },
                        self.emitter,
                        Some(self.turn_id),
                    );
                }
                Ok(decision)
            }
            Err(err) => {
                if has_preview {
                    self.emitter.emit(
                        Some(self.turn_id),
                        EventMsg::TurnDiffUpdated {
                            turn_id: self.turn_id,
                            preview: None,
                            committed_undo_ids: self.committed_undo_ids.to_vec(),
                        },
                    );
                }
                Err(err)
            }
        }
    }
}

// ============================================================================
// Turn Worker State Machine
// ============================================================================

struct RetryableTurnState {
    turn_id: TurnId,
    active_mounts: Vec<AttachmentRef>,
    active_output_dir: Option<PathBuf>,
    turn_usage: TokenUsage,
    turn_undo_ids: Vec<u64>,
    turn_exported_files: Vec<ExportedFileRecord>,
    completion_notes: Vec<String>,
    last_assistant_text: String,
}

struct SessionWorker {
    session_id: SessionId,
    deps: SessionDependencies,
    transcript: SessionTranscript,
    cache_guard: PromptCacheGuard,
    control: Arc<SessionControlState>,
    emitter: Arc<EventEmitter>,
    next_turn_id: TurnId,
    last_turn_id: TurnId,
    last_config: Option<TurnConfig>,
    last_env: Option<WorkbookEnvSnapshot>,
    meta_recorded: bool,
    catalog_advertised_for: Option<Vec<String>>,
    sandbox_caps_advertised: bool,
    last_advertised_mounts: Option<Vec<(String, bool)>>,
    last_advertised_output_dir: Option<bool>,
    retry_state: Option<RetryableTurnState>,
}

impl SessionWorker {
    fn new(
        session_id: SessionId,
        transcript: SessionTranscript,
        next_turn_id: TurnId,
        deps: SessionDependencies,
        control: Arc<SessionControlState>,
        emitter: Arc<EventEmitter>,
    ) -> Self {
        let initial_tools = deps.router.snapshot();
        let cache_guard = PromptCacheGuard::with_snapshot(&deps.system_prompt, &initial_tools);
        Self {
            session_id,
            deps,
            transcript,
            cache_guard,
            control,
            emitter,
            next_turn_id,
            last_turn_id: next_turn_id.saturating_sub(1),
            last_config: None,
            last_env: None,
            meta_recorded: false,
            catalog_advertised_for: None,
            sandbox_caps_advertised: false,
            last_advertised_mounts: None,
            last_advertised_output_dir: None,
            retry_state: None,
        }
    }

    fn run(&mut self, worker_rx: mpsc::Receiver<(WorkerCmd, CancelToken)>) {
        self.emitter.emit(
            None,
            EventMsg::SessionReady {
                session_id: self.session_id.clone(),
                wire_api: WireApi::Auto,
            },
        );

        while let Ok((cmd, attempt)) = worker_rx.recv() {
            self.emitter.attempt.store(attempt.attempt(), Ordering::Release);
            match cmd {
                WorkerCmd::SubmitTurn {
                    turn_id,
                    input,
                    config,
                } => {
                    if self.control.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    self.execute_turn(turn_id, input, config, attempt);
                }
                WorkerCmd::RetryTurn { config, refresh_reason } => {
                    if self.control.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    self.execute_retry_turn(config, refresh_reason, attempt);
                }
                WorkerCmd::Compact { instructions } => {
                    if self.control.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    self.execute_explicit_compact(instructions);
                }
                WorkerCmd::Stop => {
                    break;
                }
            }
        }

        let _ = self.finish_rollout(None, true);
    }

    fn emit_and_record_item(&mut self, turn_id: TurnId, item: AgentItem) -> Arc<AgentItem> {
        let shared = Arc::new(item);
        self.transcript.append((*shared).clone());
        self.emitter.emit(
            Some(turn_id),
            EventMsg::ItemStarted {
                turn_id,
                item: Arc::clone(&shared),
            },
        );
        self.emitter.emit(
            Some(turn_id),
            EventMsg::ItemCompleted {
                turn_id,
                item: Arc::clone(&shared),
            },
        );
        self.record_rollout_item(Some(turn_id), &shared);
        shared
    }

    fn record_rollout(&self, turn_id: Option<TurnId>, payload: RolloutPayload) {
        if let Some(rollout) = &self.deps.rollout {
            record_rollout_entry(rollout, payload, &self.emitter, turn_id);
        }
    }

    fn record_rollout_item(&self, turn_id: Option<TurnId>, item: &AgentItem) {
        if let Some(rollout) = &self.deps.rollout {
            let mut guard = rollout.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(err) = guard.record_item_entry(item) {
                self.emitter.emit(
                    turn_id,
                    EventMsg::Warning {
                        message: format!("会话日志写入失败：{err}"),
                        code: Some("rollout_write_error".to_owned()),
                    },
                );
            }
        }
    }

    fn finish_rollout(&self, turn_id: Option<TurnId>, close: bool) -> Option<String> {
        let rollout = self.deps.rollout.as_ref()?;
        let result = {
            let mut writer = rollout.lock().unwrap_or_else(|e| e.into_inner());
            if close { writer.close() } else { writer.flush() }
        };
        let err = result.err()?;
        let message = "本轮会话历史未完整保存，重新打开时可能缺少内容。";
        self.emitter.emit(turn_id, EventMsg::Warning {
            message: format!("{message} {err}"),
            code: Some("rollout_write_error".into()),
        });
        Some(message.to_owned())
    }

    fn maybe_append_env_delta(
        &mut self,
        turn_id: TurnId,
        context_mgr: &ContextManager,
        extra_notes: &[String],
    ) {
        let Ok(env) = self.deps.host.environment_snapshot() else {
            return;
        };
        let item_id = self.transcript.allocate_item_id();
        if let Some(delta_item) = context_mgr.build_environment_delta_item(
            item_id,
            turn_id,
            self.last_env.as_ref(),
            &env,
            extra_notes,
        ) {
            self.last_env = Some(env);
            self.emit_and_record_item(turn_id, delta_item);
        } else {
            self.last_env = Some(env);
        }
    }

    fn drain_steers_into_transcript(
        &mut self,
        turn_id: TurnId,
        active_mounts: &mut Vec<AttachmentRef>,
        context_mgr: &ContextManager,
    ) -> usize {
        let steers = self.control.drain_steers(self.emitter.attempt.load(Ordering::Acquire));
        if steers.is_empty() {
            return 0;
        }
        let count = steers.len();
        let mut mount_notes = Vec::new();
        for steer in steers {
            let mut attached_paths = Vec::with_capacity(steer.attachments.len());
            for att in steer.attachments {
                attached_paths.push(att.virtual_path.clone());
                if !active_mounts.iter().any(|m| m.virtual_path == att.virtual_path) {
                    mount_notes.push(format!("新增只读挂载: {}", att.virtual_path));
                    active_mounts.push(att);
                }
            }
            let id = self.transcript.allocate_item_id();
            let steer_text = steer.text;
            self.emit_and_record_item(
                turn_id,
                AgentItem::UserMessage {
                    id,
                    text: steer_text.clone(),
                    attachments: attached_paths.clone(),
                    images: Vec::new(),
                    steered: true,
                },
            );
            self.emitter.emit(
                Some(turn_id),
                EventMsg::SteerApplied {
                    turn_id,
                    item_id: id,
                    text: steer_text,
                    attachments: attached_paths,
                },
            );
        }
        if !mount_notes.is_empty() {
            self.maybe_append_env_delta(turn_id, context_mgr, &mount_notes);
        }
        count
    }

    fn run_compaction_pass(
        &mut self,
        turn_id: TurnId,
        context_mgr: &ContextManager,
        config: &TurnConfig,
        tools: &super::context::ToolSnapshot,
        custom_instructions: Option<&str>,
        force: bool,
        keep_recent_override: Option<usize>,
        deterministic_only: bool,
        cancel: &CancelToken,
    ) -> Result<Option<super::context::CompactionOutcome>, String> {
        let before_items = self.transcript.len();
        let outcome = context_mgr.maybe_compact(
            &mut self.transcript,
            self.deps.provider.as_ref(),
            CompactionOptions {
                config: &config.provider,
                system_prompt: &self.deps.system_prompt,
                tool_tokens: tools.tokens,
                previous_response_id: None,
                custom_instructions,
                force,
                keep_recent_override,
                deterministic_only,
            },
            cancel,
        )?;

        if let Some(done) = outcome {
            self.cache_guard.note_compaction();
            let after_items = self.transcript.len();

            let summary_preview = match &done.summary_item {
                AgentItem::CompactionSummary { summary_text, .. } => {
                    let preview = preview_chars(summary_text, 600);
                    (!preview.is_empty()).then_some(preview)
                }
                _ => None,
            };

            self.record_rollout(
                Some(turn_id),
                RolloutPayload::Compaction {
                    turn_id,
                    mode: done.mode,
                    tokens_before: done.tokens_before,
                    tokens_after: done.tokens_after,
                },
            );
            self.record_rollout_item(Some(turn_id), &done.summary_item);

            self.emitter.emit(
                Some(turn_id),
                EventMsg::Compacted {
                    turn_id,
                    mode: done.mode,
                    before_items,
                    after_items,
                    before_tokens: done.tokens_before,
                    after_tokens: done.tokens_after,
                    summary_preview,
                },
            );
            return Ok(Some(done));
        }

        Ok(None)
    }

    fn execute_explicit_compact(&mut self, instructions: Option<String>) {
        let config = self.last_config.clone().unwrap_or_default();
        let turn_id = self.last_turn_id;
        let cancel = CancelToken::new();
        self.control.set_active_cancel(Some(cancel.clone()));
        let context_mgr = ContextManager::new(config.provider.max_context_tokens);
        let tools = self.deps.router.snapshot();
        let tokens_before = self.transcript.estimated_tokens(&self.deps.system_prompt, tools.tokens);

        let res = self.run_compaction_pass(
            turn_id,
            &context_mgr,
            &config,
            &tools,
            instructions.as_deref(),
            true,
            None,
            false,
            &cancel,
        );

        self.control.set_active_cancel(None);
        let _ = self.finish_rollout(Some(turn_id), false);

        match res {
            Ok(Some(_)) => {}
            Ok(None) => {
                let current_items = self.transcript.len();
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::Compacted {
                        turn_id,
                        mode: CompactionMode::DeterministicFallback,
                        before_items: current_items,
                        after_items: current_items,
                        before_tokens: tokens_before,
                        after_tokens: tokens_before,
                        summary_preview: Some("当前上下文较短，无需压缩".to_owned()),
                    },
                );
            }
            Err(err) => {
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::Error {
                        message: format!("手动上下文压缩失败：{err}"),
                        detail: None,
                        recoverable: true,
                    },
                );
            }
        }
    }

    fn execute_retry_turn(
        &mut self,
        config: TurnConfig,
        refresh_reason: Option<String>,
        attempt: CancelToken,
    ) {
        let Some(saved) = self.retry_state.take() else {
            if self.transcript.is_empty() {
                self.emitter.emit(
                    None,
                    EventMsg::Error {
                        message: "没有可重试的失败推理轮次".to_owned(),
                        detail: None,
                        recoverable: true,
                    },
                );
                return;
            }
            let turn_id = self.last_turn_id.max(1);
            self.run_turn_sampling_loop(
                attempt,
                turn_id,
                config,
                Vec::new(),
                None,
                TokenUsage::default(),
                Vec::new(),
                Vec::new(),
                Vec::new(),
                String::new(),
            );
            return;
        };

        self.last_turn_id = saved.turn_id;
        self.last_config = Some(config.clone());
        let config_summary = format!(
            "retry model={} wire={:?} approval={:?} native_tools={} reasoning_effort={}",
            config.provider.model,
            config.provider.wire_api,
            config.approval_policy,
            config.provider.native_tools,
            config
                .provider
                .reasoning_effort
                .map_or("default", ReasoningEffort::as_wire_str)
        );
        self.emitter.emit(
            Some(saved.turn_id),
            EventMsg::TurnStarted {
                turn_id: saved.turn_id,
                config_summary,
            },
        );
        if let Some(reason) = refresh_reason {
            let id = self.transcript.allocate_item_id();
            self.emit_and_record_item(saved.turn_id, AgentItem::EnvironmentContext {
                id,
                turn_id: saved.turn_id,
                content: format!("[重试前复核] {reason} 请先重新读取变化的来源，再规划写入。不要重复已经提交的操作。"),
                revision: self.deps.host.current_revision().ok(),
            });
        }
        self.run_turn_sampling_loop(
            attempt,
            saved.turn_id,
            config,
            saved.active_mounts,
            saved.active_output_dir,
            saved.turn_usage,
            saved.turn_undo_ids,
            saved.turn_exported_files,
            saved.completion_notes,
            saved.last_assistant_text,
        );
    }

    fn execute_turn(
        &mut self,
        requested_turn_id: Option<TurnId>,
        input: UserInput,
        config: TurnConfig,
        attempt: CancelToken,
    ) {
        self.retry_state = None;
        let turn_id = requested_turn_id.unwrap_or(self.next_turn_id);
        self.next_turn_id = self.next_turn_id.max(turn_id.saturating_add(1));
        self.last_turn_id = turn_id;
        self.last_config = Some(config.clone());

        let context_mgr = ContextManager::new(config.provider.max_context_tokens);
        let active_mounts: Vec<AttachmentRef> = input.attachments.clone();
        let active_output_dir: Option<PathBuf> = input.output_dir.clone();

        if !self.meta_recorded {
            let doc_uid = self.deps.host.current_revision().ok().map(|r| r.doc_uid);
            self.record_rollout(
                Some(turn_id),
                RolloutPayload::SessionMeta {
                    doc_uid,
                    model: config.provider.model.clone(),
                    provider_id: config.provider.provider_id.clone(),
                    wire_api: config.provider.wire_api,
                },
            );
            self.meta_recorded = true;
        }

        let config_summary = format!(
            "model={} wire={:?} approval={:?} parallel_reads={} reasoning_effort={}",
            config.provider.model,
            config.provider.wire_api,
            config.approval_policy,
            config.enable_parallel_reads,
            config
                .provider
                .reasoning_effort
                .map_or("default", ReasoningEffort::as_wire_str)
        );
        self.emitter.emit(
            Some(turn_id),
            EventMsg::TurnStarted {
                turn_id,
                config_summary,
            },
        );
        self.record_rollout(
            Some(turn_id),
            RolloutPayload::TurnStarted {
                turn_id,
                approval_policy: config.approval_policy,
            },
        );

        // Build trailing EnvironmentContext delta (never mutating static system_prompt!).
        let mut env_notes = Vec::new();
        if self.catalog_advertised_for.as_ref() != Some(&config.enabled_skills) {
            let catalog_prompt = self
                .deps
                .skills
                .render_catalog_for_enabled(&config.enabled_skills);
            if !catalog_prompt.trim().is_empty() {
                env_notes.push(catalog_prompt);
            }
            self.catalog_advertised_for = Some(config.enabled_skills.clone());
        }
        if !self.sandbox_caps_advertised {
            if let Some(backend) = &self.deps.code_backend {
                let caps = backend.capabilities_summary();
                if !caps.trim().is_empty() {
                    env_notes.push(format!("[沙箱能力] {caps}"));
                }
            }
            self.sandbox_caps_advertised = true;
        }
        let current_mounts_sig: Vec<(String, bool)> = active_mounts
            .iter()
            .map(|m| (m.virtual_path.clone(), m.is_dir))
            .collect();
        if self.last_advertised_mounts.as_ref() != Some(&current_mounts_sig) {
            if !active_mounts.is_empty() {
                let mount_list: Vec<String> = active_mounts
                    .iter()
                    .map(|m| {
                        if m.is_dir {
                            format!("{}(目录,只读)", m.virtual_path)
                        } else {
                            format!("{}(文件,只读)", m.virtual_path)
                        }
                    })
                    .collect();
                env_notes.push(format!("[已授权只读挂载] {}", mount_list.join(", ")));
            } else if self
                .last_advertised_mounts
                .as_ref()
                .is_some_and(|prev| !prev.is_empty())
            {
                env_notes.push("[已授权只读挂载] 已清空".to_owned());
            }
            self.last_advertised_mounts = Some(current_mounts_sig);
        }
        let has_output_dir = active_output_dir.is_some();
        if self.last_advertised_output_dir != Some(has_output_dir) {
            if has_output_dir {
                env_notes.push(
                    "[已授权导出目录 /output] 仅新建写入（不可覆盖已有文件）".to_owned(),
                );
            } else if self.last_advertised_output_dir == Some(true) {
                env_notes.push("[已授权导出目录 /output] 已取消授权".to_owned());
            }
            self.last_advertised_output_dir = Some(has_output_dir);
        }
        self.maybe_append_env_delta(turn_id, &context_mgr, &env_notes);

        // Append user message item at the tail.
        let user_item_id = self.transcript.allocate_item_id();
        self.emit_and_record_item(
            turn_id,
            AgentItem::UserMessage {
                id: user_item_id,
                text: input.effective_wire_text().to_owned(),
                attachments: active_mounts
                    .iter()
                    .map(|a| a.virtual_path.clone())
                    .collect(),
                images: input.images.clone(),
                steered: false,
            },
        );

        self.run_turn_sampling_loop(
            attempt,
            turn_id,
            config,
            active_mounts,
            active_output_dir,
            TokenUsage::default(),
            Vec::new(),
            Vec::new(),
            Vec::new(),
            String::new(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn run_turn_sampling_loop(
        &mut self,
        cancel: CancelToken,
        turn_id: TurnId,
        config: TurnConfig,
        mut active_mounts: Vec<AttachmentRef>,
        active_output_dir: Option<PathBuf>,
        mut turn_usage: TokenUsage,
        mut turn_undo_ids: Vec<u64>,
        mut turn_exported_files: Vec<ExportedFileRecord>,
        mut completion_notes: Vec<String>,
        mut last_assistant_text: String,
    ) {
        self.control.set_active_cancel(Some(cancel.clone()));

        let context_mgr = ContextManager::new(config.provider.max_context_tokens);
        let mut loop_guard = TurnLoopGuard::new();
        let mut overflow_compactions = 0usize;

        let final_status = loop {
            if cancel.is_cancelled() || self.control.stopping.load(Ordering::Acquire) {
                break TurnEndStatus::Interrupted;
            }

            // 1. Drain any pending mid-turn user steers before sampling.
            self.drain_steers_into_transcript(turn_id, &mut active_mounts, &context_mgr);

            // 2. Proactive token-aware compaction before sampling.
            let tools = self.deps.router.snapshot();
            match self.run_compaction_pass(
                turn_id,
                &context_mgr,
                &config,
                &tools,
                None,
                false,
                None,
                false,
                &cancel,
            ) {
                Ok(Some(done)) => {
                    turn_usage.accumulate(done.usage);
                }
                Ok(None) => {}
                Err(_) if cancel.is_cancelled() => {
                    break TurnEndStatus::Interrupted;
                }
                Err(err) => {
                    self.emitter.emit(
                        Some(turn_id),
                        EventMsg::Warning {
                            message: format!("预防性上下文压缩跳过：{err}"),
                            code: Some("compaction_skipped".to_owned()),
                        },
                    );
                }
            }

            // 3. Verify strict Prompt Cache prefix invariance.
            let cache_check = self.cache_guard.verify_transcript(
                &self.deps.system_prompt,
                &tools,
                &self.transcript,
            );
            if let Some(warn) = cache_check.warning {
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::Warning {
                        message: warn,
                        code: Some("prompt_cache_prefix_break".to_owned()),
                    },
                );
            }

            // 4. Stream one model inference round.
            let req = ProviderRequest {
                config: config.provider.clone(),
                wire_api: config.provider.wire_api,
                system_prompt: self.deps.system_prompt.clone(),
                items: self.transcript.shared_items(),
                tools: Arc::clone(&tools.definitions),
                parallel_tool_calls: config.enable_parallel_reads,
                previous_response_id: None,
                prompt_cache_key: Some(format!("cellan-{}", self.session_id)),
            };

            let mut reasoning_item_id: Option<ItemId> = None;
            let mut assistant_item_id: Option<ItemId> = None;
            let mut last_tool_status_emit: Option<Instant> = None;
            let mut completed_payload: Option<CompletedRound> = None;
            let mut response_messages = Vec::new();
            let mut overflow_err: Option<String> = None;
            let mut provider_err: Option<String> = None;

            let emitter_ref = &self.emitter;
            let transcript_ref = &mut self.transcript;

            let stream_result = self.deps.provider.stream_round(
                req,
                cancel.clone(),
                &mut |ev| match ev {
                    ProviderEvent::ResponseStarted { .. } => {}
                    ProviderEvent::ResponseMessages(messages) => response_messages = messages,
                    ProviderEvent::ReasoningDelta(delta) => {
                        if delta.is_empty() {
                            return;
                        }
                        let id = *reasoning_item_id.get_or_insert_with(|| {
                            let new_id = transcript_ref.allocate_item_id();
                            emitter_ref.emit(
                                Some(turn_id),
                                EventMsg::ItemStarted {
                                    turn_id,
                                    item: Arc::new(AgentItem::Reasoning {
                                        id: new_id,
                                        summary: String::new(),
                                        raw_content: None,
                                        encrypted_content: None,
                                    }),
                                },
                            );
                            new_id
                        });
                        emitter_ref.emit(
                            Some(turn_id),
                            EventMsg::ItemDelta {
                                turn_id,
                                item_id: id,
                                channel: DeltaChannel::Reasoning,
                                delta,
                            },
                        );
                    }
                    ProviderEvent::TextDelta(delta) => {
                        if delta.is_empty() {
                            return;
                        }
                        let id = *assistant_item_id.get_or_insert_with(|| {
                            let new_id = transcript_ref.allocate_item_id();
                            emitter_ref.emit(
                                Some(turn_id),
                                EventMsg::ItemStarted {
                                    turn_id,
                                    item: Arc::new(AgentItem::AssistantMessage {
                                        id: new_id,
                                        text: String::new(),
                                        phase: None,
                                    }),
                                },
                            );
                            new_id
                        });
                        emitter_ref.emit(
                            Some(turn_id),
                            EventMsg::ItemDelta {
                                turn_id,
                                item_id: id,
                                channel: DeltaChannel::AssistantText,
                                delta,
                            },
                        );
                    }
                    ProviderEvent::ToolCallDelta {
                        call_id,
                        name,
                        arguments_delta,
                    } => {
                        let now = Instant::now();
                        if last_tool_status_emit
                            .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_millis(150))
                        {
                            return;
                        }
                        let id = assistant_item_id.unwrap_or(0);
                        let label = match name {
                            Some(n) if !n.is_empty() => format!("{call_id}:{n}:{arguments_delta}"),
                            _ => arguments_delta,
                        };
                        if !label.is_empty() {
                            last_tool_status_emit = Some(now);
                            emitter_ref.emit(
                                Some(turn_id),
                                EventMsg::ItemDelta {
                                    turn_id,
                                    item_id: id,
                                    channel: DeltaChannel::ToolStatus,
                                    delta: label,
                                },
                            );
                        }
                    }
                    ProviderEvent::Completed {
                        response_id,
                        visible_text,
                        reasoning,
                        encrypted_reasoning,
                        tool_calls,
                        parse_errors,
                        usage,
                        ..
                    } => {
                        completed_payload = Some(CompletedRound {
                            response_id,
                            visible_text,
                            reasoning,
                            encrypted_reasoning,
                            tool_calls,
                            parse_errors,
                            usage,
                        });
                    }
                    ProviderEvent::ContextOverflow(msg) => {
                        overflow_err = Some(msg);
                    }
                    ProviderEvent::Failed(msg) => {
                        provider_err = Some(msg);
                    }
                },
            );

            if cancel.is_cancelled() || self.control.stopping.load(Ordering::Acquire) {
                break TurnEndStatus::Interrupted;
            }

            // 5. Handle reactive context overflow recovery via forced compaction.
            let detected_overflow = overflow_err.or_else(|| {
                let candidate = provider_err
                    .as_deref()
                    .or_else(|| stream_result.as_ref().err().map(String::as_str))?;
                is_context_overflow_error(candidate).then(|| candidate.to_owned())
            });
            if let Some(ov_msg) = detected_overflow {
                if overflow_compactions < config.max_compaction_retries {
                    overflow_compactions += 1;
                    let shrink = context_mgr
                        .keep_recent_items
                        .saturating_div(1usize << overflow_compactions.min(4))
                        .max(2);
                    // On ChatCompletions (no `/responses/compact` endpoint), avoid sending
                    // another LLM summarization call that would overflow the same window;
                    // fold locally with deterministic compaction and retry immediately.
                    let deterministic_only = !self
                        .deps
                        .provider
                        .supports_remote_compaction(&config.provider);
                    match self.run_compaction_pass(
                        turn_id,
                        &context_mgr,
                        &config,
                        &tools,
                        Some("上下文超限应急压缩，请最大限度精简细节并保留关键结论"),
                        true,
                        Some(shrink),
                        deterministic_only,
                        &cancel,
                    ) {
                        Ok(Some(done)) => {
                            turn_usage.accumulate(done.usage);
                            self.emitter.emit(
                                Some(turn_id),
                                EventMsg::Warning {
                                    message: format!(
                                        "模型上下文超限，已自动压缩（第 {overflow_compactions} 次）并重试"
                                    ),
                                    code: Some("context_overflow_compacted".to_owned()),
                                },
                            );
                            continue;
                        }
                        Ok(None) => {}
                        Err(_) if cancel.is_cancelled() => {
                            break TurnEndStatus::Interrupted;
                        }
                        Err(_) => {}
                    }
                }
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::Error {
                        message: format!("上下文超出模型窗口上限：{ov_msg}"),
                        detail: None,
                        recoverable: false,
                    },
                );
                break TurnEndStatus::Failed { message: ov_msg };
            }

            if let Some(err_msg) = provider_err.or_else(|| stream_result.err()) {
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::Error {
                        message: err_msg.clone(),
                        detail: None,
                        recoverable: false,
                    },
                );
                break TurnEndStatus::Failed { message: err_msg };
            }

            let Some(mut completed) = completed_payload else {
                let msg = "模型响应流提前结束且未返回 Completed 事件".to_owned();
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::Error {
                        message: msg.clone(),
                        detail: None,
                        recoverable: false,
                    },
                );
                break TurnEndStatus::Failed { message: msg };
            };

            // 6. Commit usage, reasoning, and assistant message (stateless full-transcript mode).
            turn_usage.accumulate(completed.usage);
            self.emitter.emit(
                Some(turn_id),
                EventMsg::TokenUsageUpdated {
                    turn_id,
                    usage: turn_usage,
                },
            );

            let has_reasoning = completed.reasoning.is_some()
                || completed.encrypted_reasoning.is_some()
                || reasoning_item_id.is_some();
            if has_reasoning {
                let id = match reasoning_item_id {
                    Some(existing) => existing,
                    None => {
                        let fresh = self.transcript.allocate_item_id();
                        self.emitter.emit(
                            Some(turn_id),
                            EventMsg::ItemStarted {
                                turn_id,
                                item: Arc::new(AgentItem::Reasoning {
                                    id: fresh,
                                    summary: String::new(),
                                    raw_content: None,
                                    encrypted_content: None,
                                }),
                            },
                        );
                        fresh
                    }
                };
                let summary_text = completed
                    .reasoning
                    .as_deref()
                    .map(|r| preview_chars(r, 240))
                    .unwrap_or_default();
                let reasoning_item = Arc::new(AgentItem::Reasoning {
                    id,
                    summary: summary_text,
                    raw_content: completed.reasoning,
                    encrypted_content: completed.encrypted_reasoning,
                });
                self.transcript.append((*reasoning_item).clone());
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::ItemCompleted {
                        turn_id,
                        item: Arc::clone(&reasoning_item),
                    },
                );
                self.record_rollout_item(Some(turn_id), &reasoning_item);
            }

            if completed.tool_calls.is_empty() && completed.parse_errors.is_empty()
                && completed.visible_text.trim().is_empty()
                && response_messages.iter().all(|(text, _)| text.trim().is_empty())
                && has_reasoning
            {
                break TurnEndStatus::Failed { message: "模型没有返回正文或工具调用，请重试。".into() };
            }
            if response_messages.is_empty()
                && (!completed.visible_text.is_empty() || assistant_item_id.is_some())
            {
                // Chat Completions has no per-message phase. Its finish reason
                // ("stop", "tool_calls", ...) is never a Responses input phase.
                response_messages.push((completed.visible_text, None));
            }
            for (text, phase) in response_messages {
                let id = match assistant_item_id.take() {
                    Some(existing) => existing,
                    None => {
                        let fresh = self.transcript.allocate_item_id();
                        self.emitter.emit(
                            Some(turn_id),
                            EventMsg::ItemStarted {
                                turn_id,
                                item: Arc::new(AgentItem::AssistantMessage {
                                    id: fresh,
                                    text: String::new(),
                                    phase: None,
                                }),
                            },
                        );
                        fresh
                    }
                };
                last_assistant_text.clone_from(&text);
                let assistant_item = Arc::new(AgentItem::AssistantMessage { id, text, phase });
                self.transcript.append((*assistant_item).clone());
                self.emitter.emit(
                    Some(turn_id),
                    EventMsg::ItemCompleted {
                        turn_id,
                        item: Arc::clone(&assistant_item),
                    },
                );
                self.record_rollout_item(Some(turn_id), &assistant_item);
            }

            // 7. Handle malformed tool-call parse errors before terminal completion.
            if !completed.parse_errors.is_empty() && completed.tool_calls.is_empty() {
                match loop_guard.record_parse_error() {
                    Ok(()) => {
                        let feedback = format!(
                            "[工具调用格式纠偏] 上一轮工具调用解析失败：{}。请严格按工具参数 JSON Schema 重新输出。",
                            completed.parse_errors.join("；")
                        );
                        let id = self.transcript.allocate_item_id();
                        let rev = self.deps.host.current_revision().ok();
                        self.emit_and_record_item(
                            turn_id,
                            AgentItem::EnvironmentContext {
                                id,
                                turn_id,
                                content: feedback,
                                revision: rev,
                            },
                        );
                        continue;
                    }
                    Err(break_msg) => {
                        self.emitter.emit(
                            Some(turn_id),
                            EventMsg::Warning {
                                message: break_msg.clone(),
                                code: Some("parse_error_budget_exceeded".to_owned()),
                            },
                        );
                        completion_notes.push(break_msg.clone());
                        break TurnEndStatus::Failed { message: break_msg };
                    }
                }
            }

            // 8. If the model issued no tool calls, check whether mid-turn steers arrived
            //    while streaming; otherwise complete the turn cleanly!
            if completed.tool_calls.is_empty() {
                if self.control.has_pending_steers(cancel.attempt()) {
                    continue;
                }
                break TurnEndStatus::Completed;
            }

            // 9. Record ToolCall items & execute the tool batch via ToolOrchestrator.
            let mut invocations = Vec::with_capacity(completed.tool_calls.len());
            for tc in &mut completed.tool_calls {
                let source = self
                    .deps
                    .router
                    .get(&tc.name)
                    .map_or(ToolSource::Native, |t| t.source());
                let call_item_id = self.transcript.allocate_item_id();
                // Text fallback IDs are local to one response. Native IDs are protocol-owned.
                if !config.provider.native_tools && tc.call_id.starts_with("call_text_") {
                    tc.call_id = format!("call_text_{call_item_id}");
                }
                self.emit_and_record_item(
                    turn_id,
                    AgentItem::ToolCall {
                        id: call_item_id,
                        call_id: tc.call_id.clone(),
                        name: tc.name.clone(),
                        arguments: tc.arguments.clone(),
                        source,
                    },
                );
                invocations.push(ToolInvocation {
                    turn_id,
                    call_id: tc.call_id.clone(),
                    name: tc.name.clone(),
                    arguments: tc.arguments.clone(),
                });
            }

            let rev_before = self.deps.host.current_revision().ok();
            let progress_call_id = completed
                .tool_calls
                .iter()
                .find(|tc| tc.name == "run_python")
                .or_else(|| completed.tool_calls.first())
                .map(|tc| tc.call_id.clone())
                .unwrap_or_default();

            let progress_emitter = Arc::clone(&self.emitter);
            let progress_cb = move |ev: SandboxProgressEvent| {
                progress_emitter.emit(
                    Some(turn_id),
                    EventMsg::SandboxProgress {
                        turn_id,
                        call_id: progress_call_id.clone(),
                        elapsed_ms: ev.elapsed_ms,
                        cells_written: ev.cells_written,
                        images_inserted: ev.images_inserted,
                        files_exported: ev.files_exported,
                        host_calls: ev.host_calls,
                        label: ev.label,
                    },
                );
            };

            let tool_ctx = ToolExecutionContext {
                host: self.deps.host.as_ref(),
                code_backend: self.deps.code_backend.as_deref(),
                approval_policy: cancel.effective_policy(config.approval_policy),
                confirm_blank_writes: config.confirm_blank_writes,
                mounts: &active_mounts,
                output_dir: active_output_dir.as_deref(),
                cancel: &cancel,
                progress_sink: Some(&progress_cb),
            };

            let prompter = SessionApprovalPrompter {
                turn_id,
                committed_undo_ids: &turn_undo_ids,
                cancel: &cancel,
                control: &self.control,
                emitter: &self.emitter,
                rollout: self.deps.rollout.as_ref(),
            };

            cancel.begin_response();
            let outcomes = self.deps.orchestrator.execute_batch(
                &invocations,
                self.deps.router.as_ref(),
                &tool_ctx,
                &prompter,
                config.enable_parallel_reads,
            );

            // 10. Commit every ToolOutput to transcript & rollout (preserving committed
            //     undo_ids and exported_files even if interrupted mid-batch).
            let mut any_mutated = false;
            let mut emitted_outputs: Vec<Arc<AgentItem>> = Vec::with_capacity(outcomes.len());
            let mut all_failed_non_denied = !outcomes.is_empty();

            for outcome in outcomes {
                let res = outcome.result;
                if res.ok || outcome.is_denied {
                    all_failed_non_denied = false;
                }
                if res.mutated_workbook || !res.undo_ids.is_empty() {
                    any_mutated = true;
                }
                for uid in &res.undo_ids {
                    if !turn_undo_ids.contains(uid) {
                        turn_undo_ids.push(*uid);
                    }
                }
                if !res.undo_ids.is_empty() || res.mutated_workbook {
                    let rev_now = self.deps.host.current_revision().ok();
                    self.emitter.emit(
                        Some(turn_id),
                        EventMsg::TurnDiffUpdated {
                            turn_id,
                            preview: None,
                            committed_undo_ids: turn_undo_ids.clone(),
                        },
                    );
                    self.record_rollout(
                        Some(turn_id),
                        RolloutPayload::PatchCommitted {
                            turn_id,
                            call_id: outcome.call_id.clone(),
                            summary: res.summary.clone(),
                            undo_ids: res.undo_ids.clone(),
                            revision_after: rev_now,
                        },
                    );
                }
                if !res.exported_files.is_empty() {
                    turn_exported_files.extend(res.exported_files.iter().cloned());
                }
                for warn in res.warnings {
                    self.emitter.emit(
                        Some(turn_id),
                        EventMsg::Warning {
                            message: warn,
                            code: Some("tool_warning".to_owned()),
                        },
                    );
                }

                let mut summary = res.summary;
                if outcome.tool_name == "load_skill"
                    && res.ok
                    && let Some(skill) = res.output.get("skill")
                {
                    let skill_id = skill
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    let skill_name = skill
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default();
                    if !skill_name.is_empty() && !summary.contains(skill_name) {
                        summary = if skill_id.is_empty() || skill_id == skill_name {
                            format!("已加载技能：{skill_name}")
                        } else {
                            format!("已加载技能：{skill_name}（{skill_id}）")
                        };
                    }
                }

                let out_item_id = self.transcript.allocate_item_id();
                let shared_out = self.emit_and_record_item(
                    turn_id,
                    AgentItem::ToolOutput {
                        id: out_item_id,
                        call_id: outcome.call_id,
                        tool_name: outcome.tool_name,
                        ok: res.ok,
                        output: res.output,
                        summary,
                        is_denied: outcome.is_denied,
                        duration_ms: outcome.duration_ms,
                        undo_ids: res.undo_ids,
                        exported_files: res.exported_files,
                    },
                );
                emitted_outputs.push(shared_out);
            }

            if cancel.is_cancelled() || self.control.stopping.load(Ordering::Acquire) {
                break TurnEndStatus::Interrupted;
            }

            // 11. Append workbook environment delta if mutations changed revision/layout.
            let rev_after = self.deps.host.current_revision().ok();
            let mutated_workbook =
                any_mutated || (rev_before.is_some() && rev_after.is_some() && rev_before != rev_after);
            if mutated_workbook {
                self.maybe_append_env_delta(turn_id, &context_mgr, &[]);
            }

            // 12. Evaluate unbounded-round loop guard (nudge-before-break).
            let obs_refs: Vec<(bool, &serde_json::Value)> = emitted_outputs
                .iter()
                .filter_map(|item| match item.as_ref() {
                    AgentItem::ToolOutput { ok, output, .. } => Some((*ok, output)),
                    _ => None,
                })
                .collect();
            let obs_sig = hash_tool_observations(&obs_refs);
            match loop_guard.observe_round(
                &completed.tool_calls,
                all_failed_non_denied,
                mutated_workbook,
                obs_sig,
            ) {
                LoopCheckVerdict::Continue => {}
                LoopCheckVerdict::Nudge(nudge_msg) => {
                    self.emitter.emit(
                        Some(turn_id),
                        EventMsg::Warning {
                            message: nudge_msg.clone(),
                            code: Some("loop_guard_nudge".to_owned()),
                        },
                    );
                    let nudge_id = self.transcript.allocate_item_id();
                    self.emit_and_record_item(
                        turn_id,
                        AgentItem::EnvironmentContext {
                            id: nudge_id,
                            turn_id,
                            content: nudge_msg,
                            revision: rev_after,
                        },
                    );
                }
                LoopCheckVerdict::Break(break_reason) => {
                    self.emitter.emit(
                        Some(turn_id),
                        EventMsg::Warning {
                            message: break_reason.clone(),
                            code: Some("loop_guard_break".to_owned()),
                        },
                    );
                    completion_notes.push(break_reason.clone());
                    break TurnEndStatus::Failed {
                        message: break_reason,
                    };
                }
            }
        };

        // Turn cleanup & durable rollout flush.
        self.control.set_active_cancel(None);
        if matches!(
            final_status,
            TurnEndStatus::Failed { .. } | TurnEndStatus::Interrupted
        ) {
            self.retry_state = Some(RetryableTurnState {
                turn_id,
                active_mounts,
                active_output_dir,
                turn_usage,
                turn_undo_ids: turn_undo_ids.clone(),
                turn_exported_files: turn_exported_files.clone(),
                completion_notes: completion_notes.clone(),
                last_assistant_text: last_assistant_text.clone(),
            });
        } else {
            self.retry_state = None;
        }
        self.record_rollout(
            Some(turn_id),
            RolloutPayload::TurnFinished {
                turn_id,
                status: final_status.clone(),
                usage: turn_usage,
            },
        );
        if let Some(note) = self.finish_rollout(Some(turn_id), false) {
            completion_notes.push(note);
        }

        self.emitter.emit(
            Some(turn_id),
            EventMsg::TurnCompleted {
                turn_id,
                status: final_status,
                final_text: last_assistant_text,
                usage: turn_usage,
                undo_ids: turn_undo_ids,
                exported_files: turn_exported_files,
                completion_notes,
            },
        );
    }
}

struct CompletedRound {
    response_id: Option<String>,
    visible_text: String,
    reasoning: Option<String>,
    encrypted_reasoning: Option<String>,
    tool_calls: Vec<ProviderToolCall>,
    parse_errors: Vec<String>,
    usage: TokenUsage,
}

fn record_rollout_entry(
    rollout: &Arc<Mutex<RolloutRecorder>>,
    payload: RolloutPayload,
    emitter: &EventEmitter,
    turn_id: Option<TurnId>,
) {
    let mut guard = rollout.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(err) = guard.record_entry(payload) {
        emitter.emit(
            turn_id,
            EventMsg::Warning {
                message: format!("会话日志写入失败：{err}"),
                code: Some("rollout_write_error".to_owned()),
            },
        );
    }
}

fn preview_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

fn is_context_overflow_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("context_length_exceeded")
        || lower.contains("maximum context length")
        || lower.contains("context window")
        || lower.contains("prompt is too long")
        || lower.contains("too many tokens")
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ai_runtime::patch::{
        CollabDeliveryStatus, PatchCommitReceipt, PatchCommitStats, PatchPreview,
        PendingRoomTxKind, WorkbookPatch,
    };
    use crate::ai_runtime::protocol::{
        ApprovalPolicy, ApprovalRule, RiskLevel, WorkbookRevision,
    };
    use crate::ai_runtime::traits::{
        ApprovalRequirement, CompactionRequest, CompactionResponse, ReadQuery, SandboxSnapshot,
        SheetMetaSnapshot, StagedSandboxPatchBox, StaleCheckResult, ToolDefinition,
        ToolExecutionResult, ToolRuntime,
    };
    use crate::test_env::TestEnv;
    use serde_json::{Value as JsonValue, json};
    use std::sync::atomic::AtomicUsize;

    struct MockHost {
        revision: Mutex<WorkbookRevision>,
        wakes: AtomicUsize,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                revision: Mutex::new(WorkbookRevision::new(100, 1, 1)),
                wakes: AtomicUsize::new(0),
            }
        }
    }

    impl WorkbookHostPort for MockHost {
        fn current_revision(&self) -> Result<WorkbookRevision, String> {
            Ok(*self.revision.lock().unwrap())
        }

        fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
            let rev = *self.revision.lock().unwrap();
            Ok(WorkbookEnvSnapshot {
                revision: rev,
                workbook_name: Some("test.xlsx".to_owned()),
                active_sheet_idx: 0,
                active_sheet_name: "Sheet1".to_owned(),
                active_sheet_identity: 1,
                selection_rect: (0, 0, 0, 0),
                selection_a1: "A1".to_owned(),
                sheet_metas: vec![SheetMetaSnapshot {
                    index: 0,
                    identity: 1,
                    name: "Sheet1".to_owned(),
                    hidden: false,
                    protected: false,
                    used_bounds: Some((0, 0, 5, 3)),
                    cell_rev: rev.wb_epoch,
                    coord_rev: 1,
                }],
                ..WorkbookEnvSnapshot::default()
            })
        }

        fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
            let current = *self.revision.lock().unwrap();
            Ok(StaleCheckResult {
                is_stale: current != expected,
                current_revision: current,
                reason: (current != expected).then(|| "drifted".to_owned()),
            })
        }

        fn execute_read(
            &self,
            _query: ReadQuery,
            _cancel: &CancelToken,
        ) -> Result<JsonValue, String> {
            Ok(json!({"ok": true, "rows": 5}))
        }

        fn preview_patch(
            &self,
            patch: &WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchPreview, String> {
            Ok(PatchPreview {
                summary: patch.summary.clone(),
                risk: RiskLevel::ReversibleWrite,
                overwritten_non_blank_cells: 1,
                clears_non_blank: None,
                requires_private_parts_consent: false,
                lifts_sheet_protection: false,
                sheet_previews: Vec::new(),
                captured_revision: *self.revision.lock().unwrap(),
                settled_pending_calc: false,
                notes: Vec::new(),
            })
        }

        fn commit_patch(
            &self,
            patch: WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            let mut rev = self.revision.lock().unwrap();
            rev.wb_epoch += 1;
            let undo_id = rev.wb_epoch * 10;
            Ok(PatchCommitReceipt {
                summary: patch.summary,
                mutated_workbook: true,
                undo_ids: vec![undo_id],
                collab: CollabDeliveryStatus::LocalCommitted,
                revision_after: *rev,
                active_sheet: "Sheet1".to_owned(),
                stats: PatchCommitStats {
                    cells_written: 1,
                    ..PatchCommitStats::default()
                },
                details: json!({"ok": true, "written": 1}),
            })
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

        fn notify_ui_wake(&self) {
            self.wakes.fetch_add(1, Ordering::Relaxed);
        }
    }

    struct MockReadTool {
        delay_ms: u64,
        on_start: Option<Arc<dyn Fn() + Send + Sync>>,
    }

    impl ToolRuntime for MockReadTool {
        fn name(&self) -> &str {
            "mock_read"
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "mock_read".to_owned(),
                description: "Read mock data".to_owned(),
                parameters: json!({"type": "object"}),
                strict: false,
            }
        }

        fn is_read_only(&self) -> bool {
            true
        }

        fn assess_approval(
            &self,
            _invocation: &ToolInvocation,
            _ctx: &ToolExecutionContext<'_>,
        ) -> Result<ApprovalRequirement, String> {
            Ok(ApprovalRequirement::Approved)
        }

        fn execute(
            &self,
            invocation: &ToolInvocation,
            ctx: &ToolExecutionContext<'_>,
        ) -> Result<ToolExecutionResult, String> {
            if let Some(cb) = &self.on_start {
                cb();
            }
            if self.delay_ms > 0 {
                let steps = (self.delay_ms / 10).max(1);
                for _ in 0..steps {
                    ctx.cancel.check()?;
                    thread::sleep(Duration::from_millis(10));
                }
            }
            Ok(ToolExecutionResult::success(
                "read ok",
                json!({"ok": true, "arg": invocation.arguments}),
            ))
        }
    }

    struct MockWriteTool {
        executions: AtomicUsize,
    }

    impl ToolRuntime for MockWriteTool {
        fn name(&self) -> &str {
            "mock_write"
        }

        fn definition(&self) -> ToolDefinition {
            ToolDefinition {
                name: "mock_write".to_owned(),
                description: "Mutate mock workbook".to_owned(),
                parameters: json!({"type": "object"}),
                strict: false,
            }
        }

        fn is_read_only(&self) -> bool {
            false
        }

        fn assess_approval(
            &self,
            invocation: &ToolInvocation,
            ctx: &ToolExecutionContext<'_>,
        ) -> Result<ApprovalRequirement, String> {
            let rev = ctx.host.current_revision()?;
            let preview = ctx
                .host
                .preview_patch(&WorkbookPatch::new("mock write", Vec::new()), ctx.cancel)?;
            Ok(ApprovalRequirement::NeedsApproval {
                risk: RiskLevel::ReversibleWrite,
                summary: format!("write {}", invocation.arguments),
                detail: Some("detail".to_owned()),
                suggested_rule: Some(ApprovalRule::ToolName {
                    tool: "mock_write".to_owned(),
                }),
                preview: Some(preview),
                captured_revision: Some(rev),
            })
        }

        fn execute(
            &self,
            invocation: &ToolInvocation,
            ctx: &ToolExecutionContext<'_>,
        ) -> Result<ToolExecutionResult, String> {
            self.executions.fetch_add(1, Ordering::SeqCst);
            let receipt = ctx.host.commit_patch(
                WorkbookPatch::new(format!("write {}", invocation.arguments), Vec::new()),
                ctx.cancel,
            )?;
            Ok(ToolExecutionResult {
                ok: true,
                output: json!({"ok": true, "written": invocation.arguments}),
                summary: receipt.summary,
                undo_ids: receipt.undo_ids,
                exported_files: Vec::new(),
                mutated_workbook: receipt.mutated_workbook,
                warnings: Vec::new(),
            })
        }
    }

    type RoundHandler = Box<
        dyn Fn(ProviderRequest, CancelToken, &mut dyn FnMut(ProviderEvent)) -> Result<(), String>
            + Send
            + Sync,
    >;

    struct ScriptedProvider {
        handlers: Mutex<VecDeque<RoundHandler>>,
        seen_requests: Mutex<Vec<ProviderRequest>>,
    }

    impl ScriptedProvider {
        fn new(handlers: Vec<RoundHandler>) -> Self {
            Self {
                handlers: Mutex::new(handlers.into()),
                seen_requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl ModelProvider for ScriptedProvider {
        fn stream_round(
            &self,
            req: ProviderRequest,
            cancel: CancelToken,
            on_event: &mut dyn FnMut(ProviderEvent),
        ) -> Result<(), String> {
            self.seen_requests.lock().unwrap().push(req.clone());
            let handler = self
                .handlers
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra model round");
            handler(req, cancel, on_event)
        }

        fn compact(
            &self,
            _req: CompactionRequest,
            _cancel: CancelToken,
        ) -> Result<CompactionResponse, String> {
            Err("use fallback".to_owned())
        }
    }

    fn drain_until_turn_completed(handle: &AgentSessionHandle) -> Vec<EventMsg> {
        let mut events = Vec::new();
        loop {
            let ev = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("timed out waiting for session event");
            let is_done = matches!(ev.msg, EventMsg::TurnCompleted { .. });
            events.push(ev.msg);
            if is_done {
                break;
            }
        }
        events
    }

    fn base_deps(
        provider: Arc<dyn ModelProvider>,
        host: Arc<MockHost>,
        router: Arc<ToolRouter>,
        rollout: Option<Arc<Mutex<RolloutRecorder>>>,
    ) -> SessionDependencies {
        SessionDependencies {
            provider,
            host,
            router,
            orchestrator: Arc::new(ToolOrchestrator::new()),
            code_backend: None,
            skills: Arc::new(SkillRegistry::with_builtins()),
            rollout,
            system_prompt: "STATIC_SYSTEM_PROMPT_V1".to_owned(),
        }
    }

    #[test]
    fn mid_turn_steer_redirects_model_without_cancelling_turn() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        let (tool_started_tx, tool_started_rx) = mpsc::channel();
        let (allow_tool_tx, allow_tool_rx) = mpsc::channel();
        let allow_rx = Arc::new(Mutex::new(allow_tool_rx));
        let started_tx = Arc::new(Mutex::new(Some(tool_started_tx)));

        router.register(Arc::new(MockReadTool {
            delay_ms: 0,
            on_start: Some(Arc::new(move || {
                if let Some(tx) = started_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = allow_rx.lock().unwrap().recv_timeout(Duration::from_secs(3));
            })),
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            // Round 1: call mock_read
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: "先读取数据".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "call_1".to_owned(),
                        name: "mock_read".to_owned(),
                        arguments: json!({"sheet": "Sheet1"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 2: verify mid-turn Steer item arrived at the tail while system_prompt stayed static!
            Box::new(|req, _cancel, on_event| {
                assert_eq!(req.system_prompt, "STATIC_SYSTEM_PROMPT_V1");
                let has_steer = req.items.iter().any(|item| {
                    matches!(
                        item,
                        AgentItem::UserMessage {
                            text,
                            steered: true,
                            ..
                        } if text.contains("改成只看华东区")
                    )
                });
                assert!(has_steer, "round 2 must receive steered UserMessage");
                on_event(ProviderEvent::TextDelta("已按华东区重新汇总".to_owned()));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r2".to_owned()),
                    visible_text: "已按华东区重新汇总".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));

        let handle = AgentSession::spawn(
            "sess-steer".to_owned(),
            base_deps(provider.clone(), host, router, None),
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "汇总全国销售".to_owned(),
                    wire_text: "汇总全国销售".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();

        // Wait until tool execution starts, then inject mid-turn Op::Steer!
        tool_started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("tool should start");
        let before_steers = handle.steer_enqueued_count();
        handle
            .submit(Op::Steer {
                text: "改成只看华东区".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        assert!(
            handle.wait_for_steer_enqueued(before_steers + 1, Duration::from_secs(3)),
            "control thread must enqueue Op::Steer before releasing mock_read"
        );
        let _ = allow_tool_tx.send(());

        let events = drain_until_turn_completed(&handle);
        let done = events
            .iter()
            .find_map(|m| match m {
                EventMsg::TurnCompleted {
                    status, final_text, ..
                } => Some((status.clone(), final_text.clone())),
                _ => None,
            })
            .expect("TurnCompleted");
        assert_eq!(done.0, TurnEndStatus::Completed);
        assert_eq!(done.1, "已按华东区重新汇总");

        // Zero prompt-cache breaks!
        assert!(!events.iter().any(|m| matches!(
            m,
            EventMsg::Warning {
                code: Some(c),
                ..
            } if c == "prompt_cache_prefix_break"
        )));

        handle.stop_and_join();
    }

    #[test]
    fn approval_deny_continues_turn_and_approve_for_session_caches_rule() {
        let env = TestEnv::new("ai-session-approval");
        let rollout_path = env.path("rollout.jsonl");
        let rollout = Arc::new(Mutex::new(
            RolloutRecorder::open("sess-appr", rollout_path.clone()).unwrap(),
        ));

        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        let write_tool = Arc::new(MockWriteTool {
            executions: AtomicUsize::new(0),
        });
        router.register(write_tool.clone());

        let provider = Arc::new(ScriptedProvider::new(vec![
            // Round 1: propose write to A1 -> user will DENY with reason!
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: "准备写入 A1".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c_deny".to_owned(),
                        name: "mock_write".to_owned(),
                        arguments: json!({"cell": "A1"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 2: model sees Deny reason, adapts to B2 -> user will ApproveForSession!
            Box::new(|req, _cancel, on_event| {
                let denied_out = req.items.iter().find_map(|item| match item {
                    AgentItem::ToolOutput {
                        call_id,
                        is_denied,
                        output,
                        ..
                    } if call_id == "c_deny" => Some((*is_denied, output.clone())),
                    _ => None,
                });
                let (is_denied, out) = denied_out.expect("denied ToolOutput must be in transcript");
                assert!(is_denied);
                assert_eq!(out["reason"], "A1 是表头，请改写到 B2");

                on_event(ProviderEvent::Completed {
                    response_id: Some("r2".to_owned()),
                    visible_text: "改写到 B2".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c_b2".to_owned(),
                        name: "mock_write".to_owned(),
                        arguments: json!({"cell": "B2"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 3: write to C3 -> must auto-approve via session rule (NO prompt!)
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r3".to_owned()),
                    visible_text: "继续写入 C3".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c_c3".to_owned(),
                        name: "mock_write".to_owned(),
                        arguments: json!({"cell": "C3"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 4: final answer
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r4".to_owned()),
                    visible_text: "已避开 A1 并完成 B2 与 C3 写入".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));

        let handle = AgentSession::spawn(
            "sess-appr".to_owned(),
            base_deps(provider, host, router, Some(rollout)),
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "写入数据".to_owned(),
                    wire_text: "写入数据".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig {
                    approval_policy: ApprovalPolicy::AskEveryMutation,
                    ..TurnConfig::default()
                },
            })
            .unwrap();

        let mut approval_prompts = 0usize;
        let (status, text, undo_ids) = loop {
            let ev = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("event timeout");
            match ev.msg {
                EventMsg::ApprovalRequested { request } => {
                    approval_prompts += 1;
                    if approval_prompts == 1 {
                        assert_eq!(request.call_id, "c_deny");
                        handle
                            .submit(Op::ResolveApproval {
                                approval_id: request.approval_id,
                                decision: ApprovalDecision::Deny {
                                    reason: "A1 是表头，请改写到 B2".to_owned(),
                                },
                            })
                            .unwrap();
                    } else if approval_prompts == 2 {
                        assert_eq!(request.call_id, "c_b2");
                        handle
                            .submit(Op::ResolveApproval {
                                approval_id: request.approval_id,
                                decision: ApprovalDecision::ApproveForSession {
                                    rule: request
                                        .suggested_session_rule
                                        .expect("suggested_session_rule"),
                                },
                            })
                            .unwrap();
                    } else {
                        panic!("unexpected 3rd approval prompt after ApproveForSession!");
                    }
                }
                EventMsg::TurnCompleted {
                    status,
                    final_text,
                    undo_ids,
                    ..
                } => {
                    break (status, final_text, undo_ids);
                }
                _ => {}
            }
        };

        assert_eq!(status, TurnEndStatus::Completed);
        assert_eq!(text, "已避开 A1 并完成 B2 与 C3 写入");
        assert_eq!(approval_prompts, 2);
        assert_eq!(write_tool.executions.load(Ordering::SeqCst), 2);
        assert_eq!(undo_ids.len(), 2);

        handle.stop_and_join();

        // Preserve the decision for audit without granting authority on resume.
        let resumed = RolloutRecorder::resume_session(&rollout_path).unwrap();
        assert_eq!(
            resumed.approval_rules,
            vec![ApprovalRule::ToolName {
                tool: "mock_write".to_owned()
            }]
        );
    }

    #[test]
    fn interrupt_cancels_in_flight_stream_and_preserves_committed_items() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let entered_tx = Arc::new(Mutex::new(Some(entered_tx)));

        let provider = Arc::new(ScriptedProvider::new(vec![Box::new(
            move |_req, cancel, _on_event| {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                while !cancel.is_cancelled() {
                    thread::sleep(Duration::from_millis(10));
                }
                Err("已停止生成".to_owned())
            },
        )]));

        let handle = AgentSession::spawn(
            "sess-int".to_owned(),
            base_deps(provider, host, router, None),
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "长耗时分析".to_owned(),
                    wire_text: "长耗时分析".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();

        entered_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("provider should enter stream_round");
        handle.submit(Op::Interrupt).unwrap();

        let events = drain_until_turn_completed(&handle);
        let has_user_item = events.iter().any(|m| {
            matches!(
                m,
                EventMsg::ItemCompleted { item, .. }
                    if matches!(item.as_ref(), AgentItem::UserMessage { text, .. } if text == "长耗时分析")
            )
        });
        assert!(has_user_item, "committed user item must be preserved");
        assert!(events.iter().any(|m| matches!(
            m,
            EventMsg::TurnCompleted {
                status: TurnEndStatus::Interrupted,
                ..
            }
        )));

        handle.stop_and_join();
    }

    #[test]
    fn loop_guard_nudges_then_breaks_stuck_tool_loop_in_session() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        router.register(Arc::new(MockReadTool {
            delay_ms: 0,
            on_start: None,
        }));

        // 6 identical read calls with identical outputs: 4th nudges, 6th breaks!
        let mut handlers: Vec<RoundHandler> = Vec::new();
        for round in 1..=7_u64 {
            handlers.push(Box::new(move |_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some(format!("r{round}")),
                    visible_text: String::new(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: format!("c{round}"),
                        name: "mock_read".to_owned(),
                        arguments: json!({"sheet": "Sheet1"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }));
        }

        let provider = Arc::new(ScriptedProvider::new(handlers));
        let handle = AgentSession::spawn(
            "sess-loop".to_owned(),
            base_deps(provider, host, router, None),
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "循环测试".to_owned(),
                    wire_text: "循环测试".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();

        let events = drain_until_turn_completed(&handle);
        assert!(events.iter().any(|m| matches!(
            m,
            EventMsg::Warning {
                code: Some(c),
                ..
            } if c == "loop_guard_nudge"
        )));
        assert!(events.iter().any(|m| matches!(
            m,
            EventMsg::Warning {
                code: Some(c),
                ..
            } if c == "loop_guard_break"
        )));
        assert!(events.iter().any(|m| matches!(
            m,
            EventMsg::TurnCompleted {
                status: TurnEndStatus::Failed { .. },
                ..
            }
        )));

        handle.stop_and_join();
    }

    #[test]
    fn explicit_compact_op_emits_compacted_event() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        router.register(Arc::new(MockReadTool {
            delay_ms: 0,
            on_start: None,
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: None,
                    visible_text: "step1".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c1".to_owned(),
                        name: "mock_read".to_owned(),
                        arguments: json!({"q": 1}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: None,
                    visible_text: "done".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Compaction local LLM fallback call returns empty/err so deterministic fallback runs.
            Box::new(|_req, _cancel, _on_event| Err("skip llm".to_owned())),
        ]));

        let handle = AgentSession::spawn(
            "sess-compact".to_owned(),
            base_deps(provider, host, router, None),
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "测试手动压缩".to_owned(),
                    wire_text: "测试手动压缩".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();
        let _ = drain_until_turn_completed(&handle);

        handle
            .submit(Op::Compact {
                instructions: Some("保留核心目标".to_owned()),
            })
            .unwrap();

        let mut got_compacted = false;
        for _ in 0..10 {
            let ev = handle
                .recv_event_timeout(Duration::from_secs(3))
                .expect("wait compacted");
            if matches!(ev.msg, EventMsg::Compacted { .. }) {
                got_compacted = true;
                break;
            }
        }
        assert!(got_compacted);

        handle.stop_and_join();
    }

    #[test]
    fn resumed_session_restores_transcript_and_requires_fresh_approval() {
        let env = TestEnv::new("ai-session-resume");
        let rollout_path = env.path("resume.jsonl");
        {
            let mut rec = RolloutRecorder::open("sess-prev", rollout_path.clone()).unwrap();
            rec.record(RolloutPayload::TurnStarted {
                turn_id: 3,
                approval_policy: ApprovalPolicy::AskEveryMutation,
            })
            .unwrap();
            rec.record(RolloutPayload::Item(AgentItem::UserMessage {
                id: 1,
                text: "之前的任务目标：对账".to_owned(),
                attachments: Vec::new(),
                images: Vec::new(),
                steered: false,
            }))
            .unwrap();
            rec.record(RolloutPayload::Approval {
                approval_id: 1,
                tool_name: "mock_write".to_owned(),
                risk: RiskLevel::ReversibleWrite,
                decision: ApprovalDecision::ApproveForSession {
                    rule: ApprovalRule::ToolName {
                        tool: "mock_write".to_owned(),
                    },
                },
            })
            .unwrap();
            rec.close().unwrap();
        }

        let resumed = RolloutRecorder::resume_session(&rollout_path).unwrap();
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        let write_tool = Arc::new(MockWriteTool {
            executions: AtomicUsize::new(0),
        });
        router.register(write_tool.clone());

        let provider = Arc::new(ScriptedProvider::new(vec![
            Box::new(|req, _cancel, on_event| {
                // Must still contain restored prior user goal!
                assert!(req.items.iter().any(|it| matches!(
                    it,
                    AgentItem::UserMessage { text, .. } if text.contains("之前的任务目标：对账")
                )));
                on_event(ProviderEvent::Completed {
                    response_id: None,
                    visible_text: "继续写入 D4".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c_resumed".to_owned(),
                        name: "mock_write".to_owned(),
                        arguments: json!({"cell": "D4"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: None,
                    visible_text: "续跑完成".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));

        let deps = base_deps(provider, host, router, None);
        assert_eq!(resumed.approval_rules.len(), 1);
        // The caller may supply an existing orchestrator. Neither its live
        // grant nor the recorded grant carries over to this new session.
        deps.orchestrator.approval_store().remember(resumed.approval_rules[0].clone());
        let handle = AgentSession::spawn_resumed(resumed, deps);
        assert_eq!(handle.session_id(), "sess-prev");

        handle
            .submit(Op::SubmitTurn {
                turn_id: None,
                input: UserInput {
                    display_text: "继续写入".to_owned(),
                    wire_text: "继续写入".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig {
                    approval_policy: ApprovalPolicy::AskEveryMutation,
                    ..TurnConfig::default()
                },
            })
            .unwrap();

        loop {
            let ev = handle.recv_event_timeout(Duration::from_secs(5)).expect("approval timeout");
            match ev.msg {
                EventMsg::ApprovalRequested { request } => {
                    assert_eq!(request.call_id, "c_resumed");
                    assert_eq!(write_tool.executions.load(Ordering::SeqCst), 0);
                    handle.submit(Op::ResolveApproval {
                        approval_id: request.approval_id,
                        decision: ApprovalDecision::Approve,
                    }).unwrap();
                    break;
                }
                EventMsg::TurnCompleted { .. } => panic!("resumed write bypassed approval"),
                _ => {}
            }
        }
        let events = drain_until_turn_completed(&handle);
        // One fresh approval covers exactly this invocation.
        assert!(
            !events
                .iter()
                .any(|m| matches!(m, EventMsg::ApprovalRequested { .. }))
        );
        assert_eq!(write_tool.executions.load(Ordering::SeqCst), 1);
        assert!(events.iter().any(|m| matches!(
            m,
            EventMsg::TurnCompleted {
                turn_id: 4,
                status: TurnEndStatus::Completed,
                ..
            }
        )));

        handle.stop_and_join();
    }

    #[test]
    fn reactive_context_overflow_compacts_and_retries_successfully() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        router.register(Arc::new(MockReadTool {
            delay_ms: 0,
            on_start: None,
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            // Round 1: produce a tool call so transcript has multiple atomic groups
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: "读取数据".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c1".to_owned(),
                        name: "mock_read".to_owned(),
                        arguments: json!({"sheet": "Sheet1"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 2: simulate provider ContextOverflow!
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::ContextOverflow(
                    "maximum context length exceeded".to_owned(),
                ));
                Ok(())
            }),
            // Round 3 (immediate retry after deterministic local compaction on ChatCompletions): succeeds!
            Box::new(|req, _cancel, on_event| {
                assert!(req.items.iter().any(|it| matches!(
                    it,
                    AgentItem::CompactionSummary {
                        mode: CompactionMode::DeterministicFallback,
                        ..
                    }
                )));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r3".to_owned()),
                    visible_text: "压缩重试后完成分析".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));

        let handle = AgentSession::spawn(
            "sess-overflow".to_owned(),
            base_deps(provider, host, router, None),
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "超长上下文测试".to_owned(),
                    wire_text: "超长上下文测试".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();

        let events = drain_until_turn_completed(&handle);
        assert!(events.iter().any(|m| matches!(
            m,
            EventMsg::Compacted {
                mode: CompactionMode::DeterministicFallback,
                ..
            }
        )));
        assert!(events.iter().any(|m| matches!(
            m,
            EventMsg::TurnCompleted {
                status: TurnEndStatus::Completed,
                final_text,
                ..
            } if final_text == "压缩重试后完成分析"
        )));

        handle.stop_and_join();
    }

    #[test]
    fn output_dir_env_context_never_leaks_host_folder_basename() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        let captured_env = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_clone = Arc::clone(&captured_env);

        let provider = Arc::new(ScriptedProvider::new(vec![Box::new(
            move |req, _cancel, on_event| {
                for item in req.items.iter() {
                    if let AgentItem::EnvironmentContext { content, .. } = item {
                        captured_clone.lock().unwrap().push(content.clone());
                    }
                }
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: "ok".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            },
        )]));

        let handle = AgentSession::spawn(
            "sess-no-leak".to_owned(),
            base_deps(provider, host, router, None),
        );
        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "导出测试".to_owned(),
                    wire_text: "导出测试".to_owned(),
                    output_dir: Some(PathBuf::from("C:\\Users\\Alice\\内部机密导出")),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();

        let _ = drain_until_turn_completed(&handle);
        handle.stop_and_join();

        let envs = captured_env.lock().unwrap();
        let joined = envs.join("\n");
        assert!(joined.contains("[已授权导出目录 /output] 仅新建写入（不可覆盖已有文件）"));
        assert!(!joined.contains("内部机密导出"));
        assert!(!joined.contains("Alice"));
    }

    #[test]
    fn retry_turn_preserves_transcript_switches_native_tools_and_retains_undo_ids() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        router.register(Arc::new(MockWriteTool {
            executions: AtomicUsize::new(0),
        }));

        let seen_requests: Arc<Mutex<Vec<(bool, Vec<AgentItem>)>>> =
            Arc::new(Mutex::new(Vec::new()));
        let seen_clone = Arc::clone(&seen_requests);
        let seen_clone2 = Arc::clone(&seen_requests);

        let provider = Arc::new(ScriptedProvider::new(vec![
            // Round 1: emit write tool call (commits undo_id = 77)
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: String::new(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "w1".to_owned(),
                        name: "mock_write".to_owned(),
                        arguments: json!({"cell": "A1", "value": 17}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 2: capture items + native_tools=true, then fail transiently
            Box::new(move |req, _cancel, on_event| {
                seen_clone
                    .lock()
                    .unwrap()
                    .push((req.config.native_tools, req.items.to_vec()));
                on_event(ProviderEvent::Failed(
                    "model does not support tools".to_owned(),
                ));
                Ok(())
            }),
            // Round 3 (via Op::RetryTurn with native_tools=false): assert identical items
            Box::new(move |req, _cancel, on_event| {
                seen_clone2
                    .lock()
                    .unwrap()
                    .push((req.config.native_tools, req.items.to_vec()));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r3".to_owned()),
                    visible_text: "重试成功，A1 已写入".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));

        let handle = AgentSession::spawn(
            "sess-retry".to_owned(),
            base_deps(provider, host, router, None),
        );

        let mut cfg = TurnConfig {
            approval_policy: ApprovalPolicy::Never,
            ..TurnConfig::default()
        };
        cfg.provider.native_tools = true;

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "填写 A1".to_owned(),
                    wire_text: "填写 A1".to_owned(),
                    ..UserInput::default()
                },
                config: cfg.clone(),
            })
            .unwrap();

        let first_events = drain_until_turn_completed(&handle);
        let failed_undo_ids = first_events
            .iter()
            .find_map(|ev| match ev {
                EventMsg::TurnCompleted {
                    status: TurnEndStatus::Failed { .. },
                    undo_ids,
                    ..
                } => Some(undo_ids.clone()),
                _ => None,
            })
            .expect("first turn should end Failed with committed undo_ids");
        assert!(!failed_undo_ids.is_empty());

        // Now retry with native_tools = false on the exact same transcript.
        cfg.provider.native_tools = false;
        handle.submit(Op::RetryTurn { config: cfg, refresh_reason: None }).unwrap();

        let retry_events = drain_until_turn_completed(&handle);
        let (final_text, retry_undo_ids) = retry_events
            .iter()
            .find_map(|ev| match ev {
                EventMsg::TurnCompleted {
                    turn_id: 1,
                    status: TurnEndStatus::Completed,
                    final_text,
                    undo_ids,
                    ..
                } => Some((final_text.clone(), undo_ids.clone())),
                _ => None,
            })
            .expect("retry turn should complete on same turn_id=1");
        assert_eq!(final_text, "重试成功，A1 已写入");
        assert_eq!(retry_undo_ids, failed_undo_ids);

        let seen = seen_requests.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].0, "before retry native_tools should be true");
        assert!(!seen[1].0, "on retry native_tools should be switched to false");
        assert_eq!(
            seen[0].1, seen[1].1,
            "Op::RetryTurn must preserve the exact SessionTranscript without duplicating UserMessage"
        );

        handle.stop_and_join();
    }

    #[test]
    fn stateless_responses_session_never_chains_previous_response_id_across_rounds() {
        let seen_prev_ids: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
        let seen1 = Arc::clone(&seen_prev_ids);
        let seen2 = Arc::clone(&seen_prev_ids);

        let provider = Arc::new(ScriptedProvider::new(vec![
            Box::new(move |req, _cancel, emit| {
                seen1
                    .lock()
                    .unwrap()
                    .push(req.previous_response_id.clone());
                emit(ProviderEvent::ResponseStarted {
                    response_id: Some("resp_stateless_1".to_owned()),
                });
                emit(ProviderEvent::Completed {
                    response_id: Some("resp_stateless_1".to_owned()),
                    visible_text: String::new(),
                    reasoning: None,
                    encrypted_reasoning: Some("enc_round_1".to_owned()),
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c1".to_owned(),
                        name: "mock_read".to_owned(),
                        arguments: json!({}),
                    }],
                    parse_errors: Vec::new(),
                    usage: TokenUsage::default(),
                    finish_reason: Some("tool_calls".to_owned()),
                });
                Ok(())
            }),
            Box::new(move |req, _cancel, emit| {
                seen2
                    .lock()
                    .unwrap()
                    .push(req.previous_response_id.clone());
                emit(ProviderEvent::Completed {
                    response_id: Some("resp_stateless_2".to_owned()),
                    visible_text: "完成".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    usage: TokenUsage::default(),
                    finish_reason: Some("stop".to_owned()),
                });
                Ok(())
            }),
        ]));

        let router = Arc::new(ToolRouter::new());
        router.register(Arc::new(MockReadTool {
            delay_ms: 0,
            on_start: None,
        }));
        let host = Arc::new(MockHost::new());
        let handle = AgentSession::spawn(
            "stateless-resp-check".to_owned(),
            base_deps(provider, host, router, None),
        );

        let mut cfg = TurnConfig {
            approval_policy: ApprovalPolicy::Never,
            ..TurnConfig::default()
        };
        cfg.provider.wire_api = WireApi::Responses;
        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "读取数据".to_owned(),
                    wire_text: "读取数据".to_owned(),
                    ..UserInput::default()
                },
                config: cfg,
            })
            .unwrap();
        let _ = drain_until_turn_completed(&handle);

        let recorded = seen_prev_ids.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(
            recorded.iter().all(Option::is_none),
            "stateless full-transcript rounds must never pass previous_response_id: {recorded:?}"
        );
        handle.stop_and_join();
    }

    #[test]
    fn multi_round_timeline_event_ordering_and_structured_metadata() {
        let host = Arc::new(MockHost::new());
        let skills = Arc::new(SkillRegistry::with_builtins());
        let router = Arc::new(ToolRouter::new());
        crate::ai_runtime::tools::register_builtin_tools(&router, Arc::clone(&skills));

        let (read_started_tx, read_started_rx) = mpsc::channel();
        let (allow_read_tx, allow_read_rx) = mpsc::channel();
        let started_tx = Arc::new(Mutex::new(Some(read_started_tx)));
        let allow_rx = Arc::new(Mutex::new(allow_read_rx));

        router.register(Arc::new(MockReadTool {
            delay_ms: 25,
            on_start: Some(Arc::new(move || {
                if let Some(tx) = started_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = allow_rx.lock().unwrap().recv_timeout(Duration::from_secs(3));
            })),
        }));
        router.register(Arc::new(MockWriteTool {
            executions: AtomicUsize::new(0),
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            // Round 1: Reasoning #1 -> load_skill + mock_read (while mock_read runs, Op::Steer arrives!)
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::ReasoningDelta("第1轮思考：".to_owned()));
                on_event(ProviderEvent::ReasoningDelta(
                    "加载对账技能并读取数据".to_owned(),
                ));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: String::new(),
                    reasoning: Some("第1轮思考：加载对账技能并读取数据".to_owned()),
                    encrypted_reasoning: None,
                    tool_calls: vec![
                        ProviderToolCall {
                            call_id: "c_skill".to_owned(),
                            name: "load_skill".to_owned(),
                            arguments: json!({"skill_id": "ledger_reconcile"}),
                        },
                        ProviderToolCall {
                            call_id: "c_read".to_owned(),
                            name: "mock_read".to_owned(),
                            arguments: json!({"sheet": "Sheet1"}),
                        },
                    ],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 2: Steer drained -> Reasoning #2 (distinct item_id) -> mock_write (user denies!)
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::ReasoningDelta(
                    "第2轮思考：准备按补充要求写 B2".to_owned(),
                ));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r2".to_owned()),
                    visible_text: String::new(),
                    reasoning: Some("第2轮思考：准备按补充要求写 B2".to_owned()),
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "c_write_b2".to_owned(),
                        name: "mock_write".to_owned(),
                        arguments: json!({"cell": "B2", "value": 99}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            // Round 3: Trigger reactive ContextOverflow -> emits EventMsg::Compacted
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::ContextOverflow(
                    "maximum context length exceeded".to_owned(),
                ));
                Ok(())
            }),
            // Round 4: After compaction -> Reasoning #3 (distinct item_id) -> final AssistantMessage
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::ReasoningDelta(
                    "第3轮思考：压缩后汇总结论".to_owned(),
                ));
                on_event(ProviderEvent::TextDelta("已避开公式列并完成分析".to_owned()));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r4".to_owned()),
                    visible_text: "已避开公式列并完成分析".to_owned(),
                    reasoning: Some("第3轮思考：压缩后汇总结论".to_owned()),
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));

        let deps = SessionDependencies {
            provider,
            host,
            router,
            orchestrator: Arc::new(ToolOrchestrator::new()),
            code_backend: None,
            skills,
            rollout: None,
            system_prompt: "STATIC_SYSTEM_PROMPT_V1".to_owned(),
        };
        let handle = AgentSession::spawn("sess-timeline".to_owned(), deps);

        let mut cfg = TurnConfig {
            approval_policy: ApprovalPolicy::AskEveryMutation,
            ..TurnConfig::default()
        };
        cfg.provider.reasoning_effort = Some(ReasoningEffort::High);

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "开始对账分析".to_owned(),
                    wire_text: "开始对账分析".to_owned(),
                    ..UserInput::default()
                },
                config: cfg,
            })
            .unwrap();

        // Inject Op::Steer while mock_read is running in Round 1.
        read_started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("mock_read should start");
        let before_steers = handle.steer_enqueued_count();
        handle
            .submit(Op::Steer {
                text: "顺便把 B2 改为 99".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        assert!(
            handle.wait_for_steer_enqueued(before_steers + 1, Duration::from_secs(3)),
            "control thread must enqueue Op::Steer before releasing mock_read"
        );
        let _ = allow_read_tx.send(());

        // Drain events while denying the Round 2 write approval with a structured reason.
        let mut events = Vec::new();
        loop {
            let ev = handle
                .recv_event_timeout(Duration::from_secs(5))
                .expect("timeline event timeout");
            if let EventMsg::ApprovalRequested { ref request } = ev.msg {
                assert_eq!(request.call_id, "c_write_b2");
                handle
                    .submit(Op::ResolveApproval {
                        approval_id: request.approval_id,
                        decision: ApprovalDecision::Deny {
                            reason: "B2 是公式列，请勿覆盖".to_owned(),
                        },
                    })
                    .unwrap();
            }
            let done = matches!(ev.msg, EventMsg::TurnCompleted { .. });
            events.push(ev.msg);
            if done {
                break;
            }
        }
        handle.stop_and_join();

        // 1) Distinct reasoning item_ids across Round 1, Round 2, and Round 4 (post-compaction).
        let reasoning_completed: Vec<(usize, ItemId, String)> = events
            .iter()
            .enumerate()
            .filter_map(|(idx, msg)| match msg {
                EventMsg::ItemCompleted { item, .. } => match item.as_ref() {
                    AgentItem::Reasoning {
                        id,
                        raw_content: Some(raw),
                        ..
                    } => Some((idx, *id, raw.clone())),
                    _ => None,
                },
                _ => None,
            })
            .collect();
        assert_eq!(
            reasoning_completed.len(),
            3,
            "expected 3 separate chronological reasoning nodes, got {reasoning_completed:?}"
        );
        assert_ne!(reasoning_completed[0].1, reasoning_completed[1].1);
        assert_ne!(reasoning_completed[1].1, reasoning_completed[2].1);
        assert_ne!(reasoning_completed[0].1, reasoning_completed[2].1);
        assert!(reasoning_completed[0].2.contains("第1轮思考"));
        assert!(reasoning_completed[1].2.contains("第2轮思考"));
        assert!(reasoning_completed[2].2.contains("第3轮思考"));

        // 2) Skill load ToolOutput exposes structured skill metadata + enriched summary.
        let (idx_skill_out, skill_item) = events
            .iter()
            .enumerate()
            .find_map(|(idx, msg)| match msg {
                EventMsg::ItemCompleted { item, .. } => match item.as_ref() {
                    AgentItem::ToolOutput {
                        call_id,
                        tool_name,
                        ok: true,
                        ..
                    } if call_id == "c_skill" && tool_name == "load_skill" => {
                        Some((idx, item.as_ref()))
                    }
                    _ => None,
                },
                _ => None,
            })
            .expect("load_skill ToolOutput");
        let (sid, sname, sdesc) = skill_item
            .loaded_skill_info()
            .expect("load_skill must expose structured skill info");
        assert_eq!(sid, "ledger_reconcile");
        assert!(!sname.is_empty());
        assert!(!sdesc.is_empty());

        // 3) Read ToolOutput carries measured non-zero `duration_ms`.
        let (idx_read_out, read_duration_ms) = events
            .iter()
            .enumerate()
            .find_map(|(idx, msg)| match msg {
                EventMsg::ItemCompleted { item, .. } => match item.as_ref() {
                    AgentItem::ToolOutput {
                        call_id,
                        ok: true,
                        duration_ms,
                        ..
                    } if call_id == "c_read" => Some((idx, *duration_ms)),
                    _ => None,
                },
                _ => None,
            })
            .expect("mock_read ToolOutput");
        assert!(
            read_duration_ms >= 10,
            "expected measured duration_ms >= 10ms for 25ms mock_read, got {read_duration_ms}"
        );

        // 4) Explicit SteerApplied emitted right between Round 1 outputs and Round 2 reasoning.
        let idx_steer = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::SteerApplied {
                        turn_id: 1,
                        text,
                        ..
                    } if text == "顺便把 B2 改为 99"
                )
            })
            .expect("SteerApplied event");

        // 5) ApprovalResolved carries call_id, tool_name, and Deny reason; ToolOutput mirrors it.
        let idx_approval_denied = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::ApprovalResolved {
                        turn_id: 1,
                        call_id,
                        tool_name,
                        decision: ApprovalDecision::Deny { reason },
                        ..
                    } if call_id == "c_write_b2"
                        && tool_name == "mock_write"
                        && reason == "B2 是公式列，请勿覆盖"
                )
            })
            .expect("ApprovalResolved(Deny) event");

        let (idx_denied_out, denied_item) = events
            .iter()
            .enumerate()
            .find_map(|(idx, msg)| match msg {
                EventMsg::ItemCompleted { item, .. } => match item.as_ref() {
                    AgentItem::ToolOutput {
                        call_id,
                        ok: false,
                        is_denied: true,
                        duration_ms: 0,
                        ..
                    } if call_id == "c_write_b2" => Some((idx, item.as_ref())),
                    _ => None,
                },
                _ => None,
            })
            .expect("denied ToolOutput");
        assert_eq!(denied_item.denial_reason(), Some("B2 是公式列，请勿覆盖"));

        // 6) Compacted carries mode, before/after items & tokens, and summary_preview.
        let idx_compacted = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::Compacted {
                        turn_id: 1,
                        mode: CompactionMode::DeterministicFallback,
                        before_items,
                        after_items,
                        before_tokens,
                        after_tokens,
                        summary_preview: Some(preview),
                    } if *before_items > *after_items
                        && *before_tokens > 0
                        && *after_tokens > 0
                        && !preview.trim().is_empty()
                )
            })
            .expect("Compacted event with item/token counts and summary_preview");

        // 7) Final AssistantMessage & TurnCompleted appear strictly after post-compaction reasoning.
        let idx_assistant = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::ItemCompleted { item, .. }
                        if matches!(item.as_ref(), AgentItem::AssistantMessage { text, .. } if text == "已避开公式列并完成分析")
                )
            })
            .expect("final AssistantMessage");

        let idx_turn_done = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::TurnCompleted {
                        turn_id: 1,
                        status: TurnEndStatus::Completed,
                        final_text,
                        ..
                    } if final_text == "已避开公式列并完成分析"
                )
            })
            .expect("TurnCompleted");

        // Verify strict chronological timeline ordering end-to-end!
        assert!(reasoning_completed[0].0 < idx_skill_out);
        assert!(idx_skill_out < idx_read_out);
        assert!(idx_read_out < idx_steer);
        assert!(idx_steer < reasoning_completed[1].0);
        assert!(reasoning_completed[1].0 < idx_approval_denied);
        assert!(idx_approval_denied < idx_denied_out);
        assert!(idx_denied_out < idx_compacted);
        assert!(idx_compacted < reasoning_completed[2].0);
        assert!(reasoning_completed[2].0 < idx_assistant);
        assert!(idx_assistant < idx_turn_done);
    }

    /// F44: `EventMsg::ItemStarted` and `EventMsg::ItemCompleted` share a single
    /// `Arc<AgentItem>` allocation and preserve serde wire compatibility.
    #[test]
    fn event_msg_item_lifecycle_shares_arc_and_roundtrips_json() {
        let env = TestEnv::new("f44-event-arc");
        let rollout_path = env.path("rollout.jsonl");
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        router.register(Arc::new(MockReadTool {
            delay_ms: 0,
            on_start: None,
        }));
        let provider = Arc::new(ScriptedProvider::new(vec![
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: String::new(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "call_f44".to_owned(),
                        name: "mock_read".to_owned(),
                        arguments: json!({"sheet": "Sheet1"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::TextDelta("完成".to_owned()));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r2".to_owned()),
                    visible_text: "完成".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));
        let recorder = RolloutRecorder::open("sess-f44", rollout_path.clone()).unwrap();
        let handle = AgentSession::spawn(
            "sess-f44".to_owned(),
            base_deps(provider, host, router, Some(Arc::new(Mutex::new(recorder)))),
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "你好".to_owned(),
                    wire_text: "你好".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();

        let events = drain_until_turn_completed(&handle);
        handle.stop_and_join();

        let started_out = events.iter().find_map(|m| match m {
            EventMsg::ItemStarted { item, .. }
                if matches!(item.as_ref(), AgentItem::ToolOutput { call_id, .. } if call_id == "call_f44") =>
            {
                Some(Arc::clone(item))
            }
            _ => None,
        });
        let completed_out = events.iter().find_map(|m| match m {
            EventMsg::ItemCompleted { item, .. }
                if matches!(item.as_ref(), AgentItem::ToolOutput { call_id, .. } if call_id == "call_f44") =>
            {
                Some(Arc::clone(item))
            }
            _ => None,
        });
        let started_out = started_out.expect("ItemStarted(ToolOutput)");
        let completed_out = completed_out.expect("ItemCompleted(ToolOutput)");
        assert!(
            Arc::ptr_eq(&started_out, &completed_out),
            "ItemStarted and ItemCompleted must share one Arc<AgentItem>"
        );

        let ev = EventMsg::ItemCompleted {
            turn_id: 1,
            item: Arc::clone(&completed_out),
        };
        let encoded = serde_json::to_string(&ev).expect("serialize EventMsg");
        let decoded: EventMsg = serde_json::from_str(&encoded).expect("deserialize EventMsg");
        assert_eq!(decoded, ev);

        let resumed = RolloutRecorder::resume_session(&rollout_path).unwrap();
        assert!(resumed.transcript.items().iter().any(|i| matches!(
            i,
            AgentItem::ToolOutput { call_id, .. } if call_id == "call_f44"
        )));
        assert!(resumed.transcript.items().iter().any(|i| matches!(
            i,
            AgentItem::AssistantMessage { text, .. } if text == "完成"
        )));
    }

    #[test]
    fn m5p3d2_911_delayed_control_dispatch_waits_for_steer_enqueue_and_preserves_order() {
        let host = Arc::new(MockHost::new());
        let router = Arc::new(ToolRouter::new());
        let (tool_started_tx, tool_started_rx) = mpsc::channel();
        let (allow_tool_tx, allow_tool_rx) = mpsc::channel();
        let started_tx = Arc::new(Mutex::new(Some(tool_started_tx)));
        let allow_rx = Arc::new(Mutex::new(allow_tool_rx));
        router.register(Arc::new(MockReadTool {
            delay_ms: 0,
            on_start: Some(Arc::new(move || {
                if let Some(tx) = started_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let _ = allow_rx.lock().unwrap().recv_timeout(Duration::from_secs(3));
            })),
        }));

        let provider = Arc::new(ScriptedProvider::new(vec![
            Box::new(|_req, _cancel, on_event| {
                on_event(ProviderEvent::Completed {
                    response_id: Some("r1".to_owned()),
                    visible_text: "读取销售表".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: vec![ProviderToolCall {
                        call_id: "call_delayed_1".to_owned(),
                        name: "mock_read".to_owned(),
                        arguments: json!({"sheet": "Sheet1"}),
                    }],
                    parse_errors: Vec::new(),
                    finish_reason: Some("tool_calls".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
            Box::new(|req, _cancel, on_event| {
                let has_steer = req.items.iter().any(|item| {
                    matches!(
                        item,
                        AgentItem::UserMessage {
                            text,
                            steered: true,
                            ..
                        } if text == "延迟调度下改成只看华南区"
                    )
                });
                assert!(
                    has_steer,
                    "round 2 must receive steered UserMessage even under delayed control dispatch"
                );
                on_event(ProviderEvent::TextDelta("已按华南区完成汇总".to_owned()));
                on_event(ProviderEvent::Completed {
                    response_id: Some("r2".to_owned()),
                    visible_text: "已按华南区完成汇总".to_owned(),
                    reasoning: None,
                    encrypted_reasoning: None,
                    tool_calls: Vec::new(),
                    parse_errors: Vec::new(),
                    finish_reason: Some("stop".to_owned()),
                    usage: TokenUsage::default(),
                });
                Ok(())
            }),
        ]));

        let handle = AgentSession::spawn(
            "sess-steer-delayed".to_owned(),
            base_deps(provider, host, router, None),
        );
        // Simulate a sluggish control thread (> old 20ms sleep) to prove waiter blocks until real enqueue.
        handle.set_steer_dispatch_delay_for_test(Duration::from_millis(60));
        assert!(
            !handle.wait_for_steer_enqueued(1, Duration::from_millis(15)),
            "bounded waiter must time out when no steer has been submitted"
        );

        handle
            .submit(Op::SubmitTurn {
                turn_id: Some(1),
                input: UserInput {
                    display_text: "汇总销售".to_owned(),
                    wire_text: "汇总销售".to_owned(),
                    ..UserInput::default()
                },
                config: TurnConfig::default(),
            })
            .unwrap();

        tool_started_rx
            .recv_timeout(Duration::from_secs(3))
            .expect("mock_read should start");
        let before_steers = handle.steer_enqueued_count();
        handle
            .submit(Op::Steer {
                text: "延迟调度下改成只看华南区".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        assert!(
            handle.wait_for_steer_enqueued(before_steers + 1, Duration::from_secs(3)),
            "waiter must confirm delayed control-thread steer enqueue"
        );
        let _ = allow_tool_tx.send(());

        let events = drain_until_turn_completed(&handle);
        let idx_tool_out = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::ItemCompleted { item, .. }
                        if matches!(
                            item.as_ref(),
                            AgentItem::ToolOutput { call_id, ok: true, .. }
                                if call_id == "call_delayed_1"
                        )
                )
            })
            .expect("ToolOutput event");
        let idx_steer = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::SteerApplied { turn_id: 1, text, .. }
                        if text == "延迟调度下改成只看华南区"
                )
            })
            .expect("SteerApplied event");
        let idx_done = events
            .iter()
            .position(|msg| {
                matches!(
                    msg,
                    EventMsg::TurnCompleted {
                        status: TurnEndStatus::Completed,
                        final_text,
                        ..
                    } if final_text == "已按华南区完成汇总"
                )
            })
            .expect("TurnCompleted event");
        assert!(idx_tool_out < idx_steer && idx_steer < idx_done);
        handle.stop_and_join();
    }
}

#[cfg(test)]
pub(crate) fn offline_steer_events_for_render_tests() -> (
    AgentSessionHandle,
    mpsc::Receiver<(Op, CancelToken)>,
    mpsc::Sender<Event>,
) {
    let (op_tx, rx) = mpsc::channel();
    let (tx, event_rx) = mpsc::channel();
    (
        AgentSessionHandle {
            session_id: "offline".into(),
            op_tx,
            latest: Mutex::new(CancelToken::new()),
            event_rx,
            threads: Mutex::new(None),
            control: Arc::new(SessionControlState::new()),
        },
        rx,
        tx,
    )
}
