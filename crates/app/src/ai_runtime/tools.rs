//! Codex-style `ToolRouter` and built-in spreadsheet [`ToolRuntime`] registry.
//!
//! Owned by Wave-2 worker `tools-orch`.
//!
//! Built-in tool families:
//! - Read-only tools (eligible for parallel execution): `inspect_workbook`,
//!   `inspect_sheet`, `profile_columns`, `search_cells`, `eval_preview`,
//!   `inspect_comments`, `verify_workbook_result`, `list_skills`, `activate_skill`.
//! - Unified transactional write tool: `apply_workbook_patch`, plus thin
//!   backward-compatible aliases (`set_cells`, `fill_formula_range`,
//!   `style_range`, `manage_sheet`, `data_operation`, `manage_comments`,
//!   `manage_chart`, `manage_pivot`, `set_filter`, `set_conditional_format`,
//!   `set_validation`, `edit_structure`) that ALL lower into [`WorkbookPatch`].
//! - Sandboxed code execution tool: `run_python` (delegates to
//!   [`CodeExecutionBackend`]).
//! - Dynamic MCP tools registered from [`McpToolBridge`] at session startup.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use super::skills::SkillRegistry;
use super::traits::{ToolDefinition, ToolRuntime};

/// Thread-safe registry mapping tool names to [`ToolRuntime`] implementations.
#[derive(Default)]
pub struct ToolRouter {
    tools: RwLock<BTreeMap<String, Arc<dyn ToolRuntime>>>,
}

impl ToolRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a tool runtime by its [`ToolRuntime::name`].
    pub fn register(&self, tool: Arc<dyn ToolRuntime>) {
        let mut guard = self.tools.write().unwrap_or_else(|e| e.into_inner());
        guard.insert(tool.name().to_owned(), tool);
    }

    /// Unregisters a tool by name, returning `true` if it existed.
    pub fn unregister(&self, name: &str) -> bool {
        let mut guard = self.tools.write().unwrap_or_else(|e| e.into_inner());
        guard.remove(name).is_some()
    }

    /// Looks up a registered tool by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolRuntime>> {
        let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
        guard.get(name).cloned()
    }

    /// Returns all tool JSON-schema definitions in deterministic sorted order
    /// (preserving KV prompt cache stability across rounds).
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
        guard.values().map(|tool| tool.definition()).collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
        guard.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Registers CELLAN's built-in read, unified patch, alias, skill, and `run_python`
/// tools into `router`.
pub fn register_builtin_tools(_router: &ToolRouter, _skills: Arc<SkillRegistry>) {}
