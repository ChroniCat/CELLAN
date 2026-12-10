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
    .with_os_policy(OsPolicy {
        sleep: SleepMode::CallHost,
        ..OsPolicy::default()
    })
}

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

#[derive(Default)]
pub(super) struct Checkpoint(Option<Vec<u8>>);

impl Checkpoint {
    pub(super) fn capture(&mut self, repl: &MontyRepl) -> Result<(), String> {
        // Keep at most one encoded heap alive, even during a large new dump.
        drop(self.0.take());
        self.0 = Some(
            dump(SCRIPT_NAME, None, &[], SessionRef::Idle(repl))
                .map_err(|e| format!("failed to checkpoint Python session: {e}"))?,
        );
        Ok(())
    }

    pub(super) fn restore(&self, rejected: MontyRepl) -> Result<MontyRepl, String> {
        let bytes = self.0.as_deref().ok_or("missing Python checkpoint")?;
        // Release the rejected state before decoding the previous one. A
        // second rejection must be able to load the same immutable bytes.
        drop(rejected);
        let saved =
            Dump::load(bytes).map_err(|e| format!("failed to restore Python session: {e}"))?;
        let Session::Idle(previous) = saved.state else {
            return Err("expected an idle Python checkpoint".into());
        };
        Ok(*previous)
    }
}

#[cfg(test)]
mod tests;
