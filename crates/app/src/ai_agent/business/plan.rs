//! Typed business rule requirements shared with the sandbox host policy layer.
//!
//! Legacy prompt-regex narrow-rail planning (`Plan`, `dispatch`, `templates`) has
//! been retired in favor of the Codex-style `ai_runtime` agent loop and on-demand
//! skills (`ai_runtime/skills.rs`). Only the typed [`Requirements`] contract used
//! by `ai_sandbox::host_ops::job_rules` remains.

mod rules;
pub(crate) use rules::Requirements;
#[cfg(test)]
pub(crate) use rules::Plan;
