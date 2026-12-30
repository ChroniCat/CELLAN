//! Adapter for the linked Monty interpreter. Checkpoints are private to one
//! worker lifetime. CELLAN's durable task journals never contain VM snapshots.
use std::collections::BTreeMap;

use monty::{Dump, MontyRepl, MontyRun, Session, SessionRef, dump};
use monty_types::{CompileOptions, OsPolicy, ResourceTracker, SleepMode};

use serde::Serialize;

mod capabilities;
pub(super) mod values;

pub(crate) use capabilities::{capabilities, prompt_hint};
pub(crate) const VERSION: &str = env!("CELLAN_MONTY_VERSION");
const SCRIPT_NAME: &str = "cellan_script.py";

type Features = BTreeMap<&'static str, bool>;

#[derive(Debug, Serialize)]
pub(crate) struct Capabilities {
    pub(crate) version: &'static str,
    pub(crate) syntax: Features,
    pub(crate) modules: Features,
    pub(crate) builtins: Features,
}

/// Only an exact, tested import gives a definite answer. Importing a package
/// says nothing about the availability of one of its submodules.
pub(crate) fn module_supported(name: &str) -> Option<bool> {
    capabilities().modules.get(name).copied()
}

pub(super) fn new_repl() -> MontyRepl {
    MontyRepl::new(
        SCRIPT_NAME,
        ResourceTracker::default(),
        CompileOptions::default(),
    )
    .with_os_policy(script_policy())
}

fn script_policy() -> OsPolicy {
    OsPolicy {
        sleep: SleepMode::CallHost,
        timezone: monty_types::SandboxTimeZone::Fixed {
            offset_seconds: sheetcore::formula::functions::local_clock_offset_seconds(),
            name: None,
        },
        ..OsPolicy::default()
    }
}

#[cfg(test)]
mod m5p2a_l;

/// Worker-side parse and compile only. Unresolved names (including previous
/// snippets' globals and host functions) are looked up by the VM at run time.
pub(crate) fn compile_check(code: &str) -> Result<(), String> {
    MontyRun::new(
        code.to_owned(),
        SCRIPT_NAME,
        vec![],
        CompileOptions::default(),
    )
    .map(drop)
    .map_err(|error| {
        // Do not serialize a traceback with an arbitrarily long source line.
        let mut message = error.exc_type().to_string();
        if let Some(frame) = error.traceback().last() {
            message.push_str(&format!(" ({}:{})", frame.start.line, frame.start.column));
        }
        if let Some(detail) = error.message() {
            message.push_str(": ");
            let remaining = 2048usize.saturating_sub(message.len());
            message.push_str(&detail[..detail.floor_char_boundary(remaining.min(detail.len()))]);
        }
        message
    })
}

const CHECKPOINT_SHRINK_SLACK_BYTES: usize = 64 * 1024;

#[derive(Default)]
enum CheckpointState {
    #[default]
    None,
    /// The REPL had not executed any committed snippet when this checkpoint was recorded.
    /// Restoring drops the rejected REPL and builds a fresh `new_repl()` with zero CBOR dump/load.
    Pristine,
    /// Full CBOR dump of a previously committed non-pristine `MontyRepl` retained in-worker.
    Dumped(Vec<u8>),
    /// Full CBOR dump offloaded to the parent process's accounted checkpoint vault (F42),
    /// leaving 0 checkpoint bytes pinned inside the worker's 192 MiB Job Object during exec.
    Offloaded,
}

#[derive(Default)]
pub(super) struct Checkpoint {
    state: CheckpointState,
    dump_count: usize,
}

impl Checkpoint {
    pub(super) fn mark_pristine(&mut self) {
        self.state = CheckpointState::Pristine;
    }

    pub(super) fn mark_offloaded(&mut self) {
        self.state = CheckpointState::Offloaded;
    }

    pub(super) fn is_offloaded(&self) -> bool {
        matches!(self.state, CheckpointState::Offloaded)
    }

    pub(super) fn store_local(&mut self, bytes: Vec<u8>) {
        self.state = CheckpointState::Dumped(bytes);
    }

    pub(super) fn clear(&mut self) {
        self.state = CheckpointState::None;
    }

    pub(super) fn capture_bytes(&mut self, repl: &MontyRepl) -> Result<Vec<u8>, String> {
        // Keep at most one encoded heap alive, even during a large new dump.
        self.state = CheckpointState::None;
        let mut bytes = dump(SCRIPT_NAME, None, &[], SessionRef::Idle(repl))
            .map_err(|e| format!("failed to checkpoint Python session: {e}"))?;
        // Trim excess geometric-growth capacity so a 33 MiB dump doesn't pin 64 MiB
        // inside the worker's 192 MiB Windows Job Object.
        if bytes.capacity().saturating_sub(bytes.len()) > CHECKPOINT_SHRINK_SLACK_BYTES {
            bytes.shrink_to_fit();
        }
        self.dump_count += 1;
        Ok(bytes)
    }

    #[cfg(test)]
    pub(super) fn capture(&mut self, repl: &MontyRepl) -> Result<(), String> {
        let bytes = self.capture_bytes(repl)?;
        self.store_local(bytes);
        Ok(())
    }

    pub(super) fn restore_from_bytes(bytes: &[u8]) -> Result<MontyRepl, String> {
        let saved =
            Dump::load(bytes).map_err(|e| format!("failed to restore Python session: {e}"))?;
        let Session::Idle(previous) = saved.state else {
            return Err("expected an idle Python checkpoint".into());
        };
        Ok(*previous)
    }

    pub(super) fn restore(&self, rejected: MontyRepl) -> Result<MontyRepl, String> {
        match &self.state {
            CheckpointState::None => Err("missing Python checkpoint".into()),
            CheckpointState::Offloaded => {
                Err("offloaded Python checkpoint must be loaded from parent".into())
            }
            CheckpointState::Pristine => {
                // Release the rejected state before constructing a fresh empty REPL.
                drop(rejected);
                Ok(new_repl())
            }
            CheckpointState::Dumped(bytes) => {
                // Release the rejected state before decoding the previous one. A
                // second rejection must be able to load the same immutable bytes.
                drop(rejected);
                Self::restore_from_bytes(bytes)
            }
        }
    }

    #[cfg(test)]
    pub(super) fn dump_count(&self) -> usize {
        self.dump_count
    }

    #[cfg(test)]
    pub(super) fn is_pristine(&self) -> bool {
        matches!(self.state, CheckpointState::Pristine)
    }

    #[cfg(test)]
    pub(super) fn is_empty(&self) -> bool {
        matches!(self.state, CheckpointState::None)
    }

    #[cfg(test)]
    pub(super) fn dumped_bytes_len(&self) -> usize {
        match &self.state {
            CheckpointState::Dumped(bytes) => bytes.len(),
            _ => 0,
        }
    }
}

#[cfg(test)]
mod tests;
