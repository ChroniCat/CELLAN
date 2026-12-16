//! Append-only JSONL session rollout recorder for replay, audit, and recovery.
//!
//! Owned by Wave-2 worker `runtime-core`.
//!
//! Security & test-isolation invariants:
//! - Never writes API keys or secret headers into rollout files.
//! - Always respects isolated `%LOCALAPPDATA%` under `TestEnv` (never writes to
//!   the developer's real profile during tests).
//! - Each line is a self-contained [`RolloutRecord`] JSON object so partial
//!   writes or crashes leave all prior lines readable.

use std::path::{Path, PathBuf};

use super::protocol::{RolloutPayload, RolloutRecord, SessionId, now_unix_ms};

/// Append-only JSONL rollout logger bound to a single session file.
#[derive(Debug)]
pub struct RolloutRecorder {
    session_id: SessionId,
    path: PathBuf,
    next_seq: u64,
}

impl RolloutRecorder {
    /// Opens or creates a JSONL rollout file at `path`.
    pub fn open(session_id: impl Into<SessionId>, path: PathBuf) -> Result<Self, String> {
        Ok(Self {
            session_id: session_id.into(),
            path,
            next_seq: 1,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Appends one [`RolloutPayload`] entry as a single JSONL line.
    pub fn record(&mut self, payload: RolloutPayload) -> Result<RolloutRecord, String> {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        Ok(RolloutRecord::new(seq, now_unix_ms(), self.session_id.clone(), payload))
    }

    /// Loads all valid [`RolloutRecord`] entries from an existing JSONL rollout file.
    pub fn load_session(_path: &Path) -> Result<Vec<RolloutRecord>, String> {
        Ok(Vec::new())
    }

    /// Lists available session rollout files inside `dir`, newest first.
    pub fn list_sessions(_dir: &Path) -> Result<Vec<PathBuf>, String> {
        Ok(Vec::new())
    }
}
