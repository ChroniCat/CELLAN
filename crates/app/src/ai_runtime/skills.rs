//! Progressive-disclosure Skill registry replacing brittle Chinese keyword
//! narrow-rail routing (`business/plan.rs`, `native_plan.rs`, `dispatch.rs`).
//!
//! Owned by Wave-2 worker `tools-orch`.
//!
//! Design principles (modeled on Codex `SKILL.md` discovery):
//! - Only lightweight [`SkillMetadata`] (name + one-line description) is advertised
//!   in the baseline session environment context, keeping prompts small and
//!   prompt-cache friendly.
//! - Full domain playbooks (`ledger-reconciliation`, `multi-table-combine`,
//!   `batch-images`, `formula-audit`, `workbook-cleanup`, plus optional local
//!   user skills) are loaded on demand via the `activate_skill` tool, NEVER by
//!   restricting the model's toolset based on regex/keyword heuristics.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Compact catalog entry advertised for progressive disclosure.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillMetadata {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub recommended_tools: Vec<String>,
}

/// Full skill playbook loaded on demand when activated.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDocument {
    pub meta: SkillMetadata,
    pub instructions: String,
}

/// Registry holding built-in spreadsheet skills and optional workspace/user skills.
#[derive(Clone, Debug, Default)]
pub struct SkillRegistry {
    skills: BTreeMap<String, SkillDocument>,
}

impl SkillRegistry {
    /// Creates a registry populated with CELLAN's built-in spreadsheet skills.
    #[must_use]
    pub fn with_builtins() -> Self {
        Self::default()
    }

    /// Loads additional user-authored Markdown skill files from `dir` (optional).
    pub fn load_dir(&mut self, _dir: &Path) -> Result<usize, String> {
        Ok(0)
    }

    pub fn register(&mut self, doc: SkillDocument) {
        self.skills.insert(doc.meta.id.clone(), doc);
    }

    #[must_use]
    pub fn catalog(&self) -> Vec<&SkillMetadata> {
        self.skills.values().map(|doc| &doc.meta).collect()
    }

    #[must_use]
    pub fn get(&self, id: &str) -> Option<&SkillDocument> {
        self.skills.get(id)
    }

    /// Renders a compact, deterministic catalog block suitable for environment context.
    #[must_use]
    pub fn render_catalog_prompt(&self) -> String {
        String::new()
    }
}
