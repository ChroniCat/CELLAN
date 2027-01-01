//! Codex-style `ToolRouter` and built-in spreadsheet [`ToolRuntime`] registry.
//!
//! Owned by Wave-2 worker `tools-orch`.
//!
//! Built-in tool families:
//! - Read-only parallel-safe tools: `inspect_workbook`, `inspect_sheet`,
//!   `profile_columns`, `search_cells`, `eval_preview`, `inspect_comments`,
//!   `verify_workbook_result`, `list_skills`, `load_skill`.
//! - Unified transactional write tool: `apply_workbook_patch`, plus 12 thin
//!   compatibility adapters (`set_cells`, `fill_formula_range`, `style_range`,
//!   `manage_sheet`, `data_operation`, `manage_comments`, `manage_chart`,
//!   `manage_pivot`, `set_filter`, `set_conditional_format`, `set_validation`,
//!   `edit_structure`) that ALL compile directly into [`WorkbookPatch`] and share
//!   one preview / approval / commit / room-receipt path.
//! - Sandboxed code execution tool: `run_python` (concise schema with optional
//!   declarative `slice`, delegating execution to [`CodeExecutionBackend`]).
//! - Dynamic MCP tools mounted from [`McpToolBridge`] in deterministic sorted
//!   tool-definition order for KV Prompt Cache stability.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use serde_json::{Value as JsonValue, json};

use super::patch::{
    BorderPreset, BorderSidePatch, CellInputValue, CellPatch, ChartOpSpec, CollabDeliveryStatus,
    CommentActionKind, CommentPatchOp, ConditionalFormatSpec, DataOpKind, DiagonalBorderPatch,
    FillPatternPatch, FilterCompareOp, FilterOpSpec, HorizontalAlign, ImageFitMode,
    ImageInsertSpec, PatchCommitReceipt, PatchOp, PatchPreview, PivotOpSpec, RichRunPatch,
    SheetOpKind, StructureOpKind, StylePatch, ValidationSpec, VerticalAlign, WorkbookPatch,
};
use super::protocol::{
    ApprovalDecision, ApprovalPolicy, ApprovalRequest, ApprovalRule, ExportedFileRecord, RiskLevel,
    ToolSource, WorkbookRevision,
};
use super::sheet_ref;
use super::skills::SkillRegistry;
use super::traits::{
    ApprovalPrompter, ApprovalRequirement, CancelToken, CodeExecRequest, McpToolBridge, PreparationError,
    PreparedTool, ReadQuery, WorkbookEnvSnapshot,
    SandboxBackendKind, SliceMode, SliceSpec, ToolDefinition, ToolExecutionContext,
    ToolExecutionResult, ToolInvocation, ToolRunError, ToolRuntime,
};

/// Overwrite count threshold at which `ApprovalPolicy::OnRequest` escalates
/// reversible cell writes to `BulkOrStructural` confirmation.
pub const BULK_OVERWRITE_CONFIRM_THRESHOLD: usize = 50;

// ============================================================================
// ToolRouter + Dynamic MCP Bridge Mounting
// ============================================================================

#[derive(Default)]
struct ToolRegistry {
    entries: BTreeMap<String, Arc<dyn ToolRuntime>>,
    snapshot: std::sync::OnceLock<Arc<super::context::ToolSnapshot>>,
}

/// Thread-safe registry mapping tool names to [`ToolRuntime`] implementations.
#[derive(Default)]
pub struct ToolRouter {
    tools: RwLock<ToolRegistry>,
}

impl ToolRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers or replaces a tool runtime by its [`ToolRuntime::name`].
    pub fn register(&self, tool: Arc<dyn ToolRuntime>) {
        let mut guard = self.tools.write().unwrap_or_else(|e| e.into_inner());
        guard.entries.insert(tool.name().to_owned(), tool);
        guard.snapshot.take();
    }

    /// Unregisters a tool by name, returning `true` if it existed.
    pub fn unregister(&self, name: &str) -> bool {
        let mut guard = self.tools.write().unwrap_or_else(|e| e.into_inner());
        if guard.entries.remove(name).is_some() {
            guard.snapshot.take();
            true
        } else {
            false
        }
    }

    /// Looks up a registered tool by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<Arc<dyn ToolRuntime>> {
        let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
        guard.entries.get(name).cloned()
    }

    /// Returns all registered tool names in deterministic lexicographic order.
    #[must_use]
    pub fn tool_names(&self) -> Vec<String> {
        let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
        guard.entries.keys().cloned().collect()
    }

    /// Returns all tool JSON-schema definitions in deterministic sorted order
    /// (preserving KV Prompt Cache prefix stability across rounds).
    #[must_use]
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.snapshot().definitions.to_vec()
    }

    /// A single registry generation supplies the schema, hash and token budget.
    /// Registration invalidates them atomically without disturbing in-flight calls.
    pub(super) fn snapshot(&self) -> Arc<super::context::ToolSnapshot> {
        let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
        Arc::clone(guard.snapshot.get_or_init(|| {
            let defs = guard.entries.values().map(|tool| tool.definition()).collect();
            Arc::new(super::context::ToolSnapshot::new(defs))
        }))
    }

    /// Discovers tools from an [`McpToolBridge`] and registers them into the
    /// router in deterministic sorted order.
    pub fn register_mcp_bridge(
        &self,
        bridge: Arc<dyn McpToolBridge>,
        cancel: &CancelToken,
    ) -> Result<usize, String> {
        let mut specs = bridge.list_tools(cancel)?;
        specs.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
        let mut count = 0usize;
        for spec in specs {
            if spec.qualified_name.trim().is_empty() {
                continue;
            }
            self.register(Arc::new(super::mcp::McpToolAdapter::new(
                spec,
                Arc::clone(&bridge),
            )));
            count += 1;
        }
        Ok(count)
    }

    #[must_use]
    pub fn len(&self) -> usize {
        let guard = self.tools.read().unwrap_or_else(|e| e.into_inner());
        guard.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Registers CELLAN's built-in read, skill, unified patch, compatibility
/// adapter, and `run_python` tools into `router`.
pub fn register_builtin_tools(router: &ToolRouter, skills: Arc<SkillRegistry>) {
    // 1. Read-only parallel-safe workbook query tools (8)
    for kind in [
        ReadOnlyToolKind::InspectWorkbook,
        ReadOnlyToolKind::InspectSheet,
        ReadOnlyToolKind::InspectSheetObjects,
        ReadOnlyToolKind::SearchCells,
        ReadOnlyToolKind::ProfileColumns,
        ReadOnlyToolKind::EvalPreview,
        ReadOnlyToolKind::InspectComments,
        ReadOnlyToolKind::VerifyWorkbookResult,
    ] {
        router.register(Arc::new(ReadOnlyWorkbookTool { kind }));
    }

    // 2. Read-only progressive-disclosure skill tools (2)
    router.register(Arc::new(ListSkillsTool {
        skills: Arc::clone(&skills),
    }));
    router.register(Arc::new(LoadSkillTool { skills }));

    // 3. Unified apply_workbook_patch + 12 thin compatibility adapters (13)
    for kind in PATCH_TOOLS {
        router.register(Arc::new(PatchTool { kind }));
    }

    // 4. Sandboxed Python execution tool (1)
    router.register(Arc::new(RunPythonTool));
}

#[cfg(test)]
pub(crate) fn parse_patch_for_test(tool_name: &str, args: &JsonValue) -> Result<WorkbookPatch, String> {
    let kind = match tool_name {
        "apply_workbook_patch" => PatchToolKind::ApplyWorkbookPatch,
        "set_cells" => PatchToolKind::SetCells,
        "fill_formula_range" => PatchToolKind::FillFormulaRange,
        "style_range" => PatchToolKind::StyleRange,
        "manage_sheet" => PatchToolKind::ManageSheet,
        "data_operation" => PatchToolKind::DataOperation,
        "manage_comments" => PatchToolKind::ManageComments,
        "manage_chart" => PatchToolKind::ManageChart,
        "manage_pivot" => PatchToolKind::ManagePivot,
        "set_filter" => PatchToolKind::SetFilter,
        "set_conditional_format" => PatchToolKind::SetConditionalFormat,
        "set_validation" => PatchToolKind::SetValidation,
        "edit_structure" => PatchToolKind::EditStructure,
        other => return Err(format!("unknown patch tool {other}")),
    };
    PatchTool { kind }.compile_patch(args)
}

#[cfg(test)]
pub(crate) fn parse_read_query_for_test(tool_name: &str, args: &JsonValue) -> Result<ReadQuery, String> {
    let kind = match tool_name {
        "inspect_workbook" => ReadOnlyToolKind::InspectWorkbook,
        "inspect_sheet" => ReadOnlyToolKind::InspectSheet,
        "inspect_sheet_objects" => ReadOnlyToolKind::InspectSheetObjects,
        "search_cells" => ReadOnlyToolKind::SearchCells,
        "profile_columns" => ReadOnlyToolKind::ProfileColumns,
        "eval_preview" => ReadOnlyToolKind::EvalPreview,
        "inspect_comments" => ReadOnlyToolKind::InspectComments,
        "verify_workbook_result" => ReadOnlyToolKind::VerifyWorkbookResult,
        other => return Err(format!("unknown read tool {other}")),
    };
    ReadOnlyWorkbookTool { kind }.build_query(args)
}

// ============================================================================
// Read-Only Workbook Tools
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadOnlyToolKind {
    InspectWorkbook,
    InspectSheet,
    InspectSheetObjects,
    SearchCells,
    ProfileColumns,
    EvalPreview,
    InspectComments,
    VerifyWorkbookResult,
}

struct ReadOnlyWorkbookTool {
    kind: ReadOnlyToolKind,
}

impl ReadOnlyWorkbookTool {
    fn build_query(&self, args: &JsonValue) -> Result<ReadQuery, String> {
        let obj = expect_object_or_null(args)?;
        match self.kind {
            ReadOnlyToolKind::InspectWorkbook => Ok(ReadQuery::InspectWorkbook),
            ReadOnlyToolKind::InspectSheet => Ok(ReadQuery::InspectSheet {
                sheet: opt_sheet_name(obj)?,
                range: opt_non_empty_str(obj, "range")?,
                include_styles: opt_bool(obj, "include_styles")?.unwrap_or(false),
                include_rich: opt_bool(obj, "include_rich")?.unwrap_or(false),
                include_meta: opt_bool(obj, "include_meta")?.unwrap_or(false),
            }),
            ReadOnlyToolKind::InspectSheetObjects => {
                let kinds = match obj.get("kinds") {
                    None | Some(JsonValue::Null) => None,
                    Some(_) => Some(req_string_array(obj, "kinds")?),
                };
                Ok(ReadQuery::InspectSheetObjects {
                    sheet: opt_sheet_name(obj)?,
                    kinds,
                })
            }
            ReadOnlyToolKind::SearchCells => Ok(ReadQuery::SearchCells {
                query: req_non_empty_str(obj, "query")?,
                sheet: opt_sheet_name(obj)?,
                skip_hidden: opt_bool(obj, "skip_hidden")?.unwrap_or(false),
                match_case: opt_bool(obj, "match_case")?.unwrap_or(false),
                whole_cell: opt_bool(obj, "whole_cell")?.unwrap_or(false),
                offset: opt_usize(obj, "offset")?.unwrap_or(0),
            }),
            ReadOnlyToolKind::ProfileColumns => {
                let range = req_non_empty_str(obj, "range")?;
                let mode = opt_non_empty_str(obj, "mode")?;
                let exact = match mode.as_deref() {
                    None | Some("sample") => false,
                    Some("exact") => true,
                    Some(other) => {
                        return Err(format!("mode 仅支持 sample 或 exact，收到：{other}"));
                    }
                };
                let header = opt_bool(obj, "header")?.unwrap_or(true);
                let skip_hidden = opt_bool(obj, "skip_hidden")?.unwrap_or(false);
                Ok(ReadQuery::ProfileColumns {
                    sheet: opt_sheet_name(obj)?,
                    range,
                    exact,
                    header,
                    skip_hidden,
                })
            }
            ReadOnlyToolKind::EvalPreview => Ok(ReadQuery::EvalPreview {
                formula: req_non_empty_str(obj, "formula")?,
                sheet: opt_sheet_name(obj)?,
                at_cell: opt_non_empty_str(obj, "at_cell")?,
            }),
            ReadOnlyToolKind::InspectComments => {
                let status = opt_non_empty_str(obj, "status")?;
                if let Some(ref s) = status
                    && !matches!(
                        s.as_str(),
                        "all" | "open" | "resolved" | "threaded" | "legacy"
                    )
                {
                    return Err(format!("无效批注状态 status：{s}"));
                }
                let limit = opt_usize(obj, "limit")?;
                if limit == Some(0) {
                    return Err("limit 必须大于 0".to_owned());
                }
                Ok(ReadQuery::InspectComments {
                    sheet: opt_sheet_name(obj)?,
                    status,
                    author: opt_non_empty_str(obj, "author")?,
                    query: opt_non_empty_str(obj, "query")?,
                    limit,
                })
            }
            ReadOnlyToolKind::VerifyWorkbookResult => {
                let _range = req_non_empty_str(obj, "range")?;
                if obj
                    .get("expected_amount")
                    .is_some_and(|v| !v.is_null())
                    && obj.get("amount_col").is_none_or(JsonValue::is_null)
                {
                    return Err("指定 expected_amount 时必须同时提供 amount_col".to_owned());
                }
                for key in [
                    "expected_rows",
                    "expected_data_cells",
                    "expected_image_rows",
                ] {
                    if let Some(val) = obj.get(key)
                        && !val.is_null()
                        && val.as_u64().is_none()
                    {
                        return Err(format!("{key} 必须是非负整数"));
                    }
                }
                Ok(ReadQuery::VerifyWorkbookResult { args: args.clone() })
            }
        }
    }
}

impl ToolRuntime for ReadOnlyWorkbookTool {
    fn name(&self) -> &str {
        match self.kind {
            ReadOnlyToolKind::InspectWorkbook => "inspect_workbook",
            ReadOnlyToolKind::InspectSheet => "inspect_sheet",
            ReadOnlyToolKind::InspectSheetObjects => "inspect_sheet_objects",
            ReadOnlyToolKind::SearchCells => "search_cells",
            ReadOnlyToolKind::ProfileColumns => "profile_columns",
            ReadOnlyToolKind::EvalPreview => "eval_preview",
            ReadOnlyToolKind::InspectComments => "inspect_comments",
            ReadOnlyToolKind::VerifyWorkbookResult => "verify_workbook_result",
        }
    }

    fn definition(&self) -> ToolDefinition {
        let str_schema = json!({"type": "string"});
        let bool_schema = json!({"type": "boolean"});
        match self.kind {
            ReadOnlyToolKind::InspectWorkbook => ToolDefinition {
                name: self.name().to_owned(),
                description: "只读获取工作簿全部工作表列表、当前选区和基础样本预览。".to_owned(),
                parameters: json!({"type": "object", "properties": {}, "required": []}),
                strict: false,
            },
            ReadOnlyToolKind::InspectSheet => ToolDefinition {
                name: self.name().to_owned(),
                description: "只读检查指定工作表或 A1 区域的单元格值、类型、公式、数字格式，以及可选的视觉样式（include_styles）、富文本分段（include_rich）与合并/超链接/隐藏行列元数据（include_meta）。返回 truncated 标志；省略 range 时另返回整表已用区域 used_bounds。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "include_styles": bool_schema,
                        "include_rich": bool_schema,
                        "include_meta": bool_schema
                    },
                    "required": []
                }),
                strict: false,
            },
            ReadOnlyToolKind::InspectSheetObjects => ToolDefinition {
                name: self.name().to_owned(),
                description: "只读查询工作表及工作簿的完整结构与对象清单：合并单元格、图表、透视表、超级表、条件格式、数据验证、筛选状态、图片、形状、迷你图、超链接、富文本格、名称管理器、冻结/页面设置/保护与视图元数据。可传 kinds 按需过滤。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "kinds": {
                            "type": "array",
                            "items": {
                                "type": "string",
                                "enum": [
                                    "merges", "charts", "pivots", "tables", "conditional_formats",
                                    "validations", "filters", "images", "shapes", "sparklines",
                                    "hyperlinks", "rich_cells", "defined_names", "sheet_meta"
                                ]
                            }
                        }
                    },
                    "required": []
                }),
                strict: false,
            },
            ReadOnlyToolKind::SearchCells => ToolDefinition {
                name: self.name().to_owned(),
                description: "只读检索匹配显示文本、原始值、错误值或公式片段的单元格位置；支持 skip_hidden、match_case、whole_cell 与 offset 分页。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": str_schema,
                        "sheet": str_schema,
                        "skip_hidden": bool_schema,
                        "match_case": bool_schema,
                        "whole_cell": bool_schema,
                        "offset": {"type": "integer", "minimum": 0}
                    },
                    "required": ["query"]
                }),
                strict: false,
            },
            ReadOnlyToolKind::ProfileColumns => ToolDefinition {
                name: self.name().to_owned(),
                description: "只读按列统计类型、空值、合计、均值、极值、错误分类与去重数（最多 64 列），样本与表头使用显示格式。sample 抽样前 4000 行，exact 全量扫描；支持 skip_hidden 跳过隐藏行。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "mode": {"type": "string", "enum": ["sample", "exact"]},
                        "header": bool_schema,
                        "skip_hidden": bool_schema
                    },
                    "required": ["range"]
                }),
                strict: false,
            },
            ReadOnlyToolKind::EvalPreview => ToolDefinition {
                name: self.name().to_owned(),
                description: "无副作用试算单个 Excel 公式并返回类型、标量或动态数组预览；可指定 at_cell 作为求值锚点。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "formula": str_schema,
                        "sheet": str_schema,
                        "at_cell": str_schema
                    },
                    "required": ["formula"]
                }),
                strict: false,
            },
            ReadOnlyToolKind::InspectComments => ToolDefinition {
                name: self.name().to_owned(),
                description: "只读查询传统批注与线程会话，可按状态、作者或关键词筛选。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "status": {"type": "string", "enum": ["all", "open", "resolved", "threaded", "legacy"]},
                        "author": str_schema,
                        "query": str_schema,
                        "limit": {"type": "integer", "minimum": 1}
                    },
                    "required": []
                }),
                strict: false,
            },
            ReadOnlyToolKind::VerifyWorkbookResult => ToolDefinition {
                name: self.name().to_owned(),
                description: "只读核对已写入区域的行数、图片行数或金额（按分核对），返回 actual、matched 与差异样本。expected_amount 须配 amount_col。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "header": bool_schema,
                        "image_col": {"type": ["integer", "string"]},
                        "amount_col": {"type": ["integer", "string"]},
                        "expected_rows": {"type": "integer", "minimum": 0},
                        "expected_data_cells": {"type": "integer", "minimum": 0},
                        "expected_image_rows": {"type": "integer", "minimum": 0},
                        "expected_amount": {"type": ["number", "string"]}
                    },
                    "required": ["range"]
                }),
                strict: false,
            },
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn validate_arguments(&self, args: &JsonValue) -> Result<(), String> {
        self.build_query(args).map(|_| ())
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
        let query = self.build_query(&invocation.arguments)?;
        let output = ctx.host.execute_read(query, ctx.cancel)?;
        let ok = output
            .get("ok")
            .and_then(JsonValue::as_bool)
            .unwrap_or(true);
        let summary = if ok {
            format!("已完成只读查询 {}", self.name())
        } else {
            format!("只读查询 {} 返回异常", self.name())
        };
        Ok(ToolExecutionResult {
            ok,
            output,
            summary,
            undo_ids: Vec::new(),
            exported_files: Vec::new(),
            mutated_workbook: false,
            warnings: Vec::new(),
        })
    }
}

// ============================================================================
// Progressive-Disclosure Skill Tools (`list_skills`, `load_skill`)
// ============================================================================

struct ListSkillsTool {
    skills: Arc<SkillRegistry>,
}

impl ToolRuntime for ListSkillsTool {
    fn name(&self) -> &str {
        "list_skills"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "list_skills".to_owned(),
            description: "列出所有可用的领域操作手册（名称与触发说明），用于按需加载专业规则。".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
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
        _invocation: &ToolInvocation,
        _ctx: &ToolExecutionContext<'_>,
    ) -> Result<ToolExecutionResult, String> {
        let catalog = self.skills.catalog();
        let count = catalog.len();
        Ok(ToolExecutionResult::success(
            format!("已列出 {count} 项可用领域技能"),
            json!({
                "ok": true,
                "count": count,
                "skills": catalog,
            }),
        ))
    }
}

struct LoadSkillTool {
    skills: Arc<SkillRegistry>,
}

impl LoadSkillTool {
    fn extract_skill_id(args: &JsonValue) -> Result<String, String> {
        let obj = expect_object(args)?;
        for key in ["skill_id", "id", "name"] {
            if let Some(val) = opt_non_empty_str(obj, key)? {
                return Ok(val);
            }
        }
        Err("缺少必填参数 skill_id".to_owned())
    }
}

impl ToolRuntime for LoadSkillTool {
    fn name(&self) -> &str {
        "load_skill"
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "load_skill".to_owned(),
            description: "按 skill_id 加载指定领域技能的完整操作手册与核验清单（渐进式披露）。".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "skill_id": {
                        "type": "string",
                        "description": "要加载的技能 ID，例如 ledger_reconcile、table_combine、image_batch_insert、sheet_split_export、data_clean_dedup、formula_audit"
                    }
                },
                "required": ["skill_id"]
            }),
            strict: false,
        }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn validate_arguments(&self, args: &JsonValue) -> Result<(), String> {
        Self::extract_skill_id(args).map(|_| ())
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
        _ctx: &ToolExecutionContext<'_>,
    ) -> Result<ToolExecutionResult, String> {
        let requested = Self::extract_skill_id(&invocation.arguments)?;
        let Some(doc) = self.skills.get(&requested) else {
            let available: Vec<&str> = self
                .skills
                .catalog()
                .into_iter()
                .map(|m| m.id.as_str())
                .collect();
            return Ok(ToolExecutionResult {
                ok: false,
                output: json!({
                    "ok": false,
                    "error_code": "skill_not_found",
                    "error": format!("未找到技能 `{requested}`"),
                    "available_skills": available,
                }),
                summary: format!("未找到技能 {requested}"),
                undo_ids: Vec::new(),
                exported_files: Vec::new(),
                mutated_workbook: false,
                warnings: Vec::new(),
            });
        };

        Ok(ToolExecutionResult::success(
            format!("已加载技能 {}", doc.meta.id),
            json!({
                "ok": true,
                "skill": {
                    "id": doc.meta.id,
                    "name": doc.meta.name,
                    "description": doc.meta.description,
                    "recommended_tools": doc.meta.recommended_tools,
                    "instructions": doc.instructions,
                }
            }),
        ))
    }
}

// ============================================================================
// Unified `apply_workbook_patch` + 12 Thin Compatibility Adapters
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PatchToolKind {
    ApplyWorkbookPatch,
    SetCells,
    FillFormulaRange,
    StyleRange,
    ManageSheet,
    DataOperation,
    ManageComments,
    ManageChart,
    ManagePivot,
    SetFilter,
    SetConditionalFormat,
    SetValidation,
    EditStructure,
}

const PATCH_TOOLS: [PatchToolKind; 13] = [
    PatchToolKind::ApplyWorkbookPatch,
    PatchToolKind::SetCells,
    PatchToolKind::FillFormulaRange,
    PatchToolKind::StyleRange,
    PatchToolKind::ManageSheet,
    PatchToolKind::DataOperation,
    PatchToolKind::ManageComments,
    PatchToolKind::ManageChart,
    PatchToolKind::ManagePivot,
    PatchToolKind::SetFilter,
    PatchToolKind::SetConditionalFormat,
    PatchToolKind::SetValidation,
    PatchToolKind::EditStructure,
];

#[derive(Default)]
pub(super) struct BatchSheetUse {
    pub switches_sheet: bool,
    pub needs_previous_sheet: bool,
}

// Do not clone large edit arrays. Only the batch-local dependency is interesting;
// the normal typed parser still decides whether a command is valid.
pub(super) fn batch_sheet_use(tool: &str, args: &JsonValue) -> BatchSheetUse {
    let mut uses = BatchSheetUse::default();
    let Some(kind) = PATCH_TOOLS
        .into_iter()
        .find(|&kind| (PatchTool { kind }).name() == tool)
    else {
        return uses;
    };
    let mut observe = |management: bool, args: &JsonValue| {
        let text = |key: &str| args.get(key).and_then(JsonValue::as_str).map(str::trim);
        if management {
            uses.switches_sheet |= text("action").or_else(|| text("op")) == Some("switch");
        } else if !uses.switches_sheet && text("sheet").is_none_or(str::is_empty) {
            uses.needs_previous_sheet = true;
        }
    };
    if kind == PatchToolKind::ApplyWorkbookPatch {
        if let Some(ops) = args.get("ops").and_then(JsonValue::as_array) {
            for op in ops {
                let tag = op.get("op").and_then(JsonValue::as_str).map(str::trim);
                if tag == Some("defined_names") {
                    continue;
                }
                observe(tag == Some("manage_sheet"), op);
            }
        }
    } else {
        observe(kind == PatchToolKind::ManageSheet, args);
    }
    uses
}

struct PatchTool {
    kind: PatchToolKind,
}

impl PatchTool {
    fn compile_patch(&self, args: &JsonValue) -> Result<WorkbookPatch, String> {
        let mut patch = self.compile_ops(args)?;
        patch.check_size_limits()?;
        patch.expected_revision = match args.get("expected_revision") {
            None | Some(JsonValue::Null) => None,
            Some(val) => Some(
                serde_json::from_value::<WorkbookRevision>(val.clone())
                    .map_err(|e| format!("expected_revision 格式无效：{e}"))?,
            ),
        };
        Ok(patch)
    }

    fn compile_ops(&self, args: &JsonValue) -> Result<WorkbookPatch, String> {
        match self.kind {
            PatchToolKind::ApplyWorkbookPatch => parse_workbook_patch(args),
            PatchToolKind::SetCells => {
                let obj = expect_object(args)?;
                let op = parse_set_cells_op(obj)?;
                let count = match &op {
                    PatchOp::SetCells { edits, .. } => edits.len(),
                    _ => 0,
                };
                Ok(WorkbookPatch::single(
                    format!("批量写入 {count} 个单元格"),
                    op,
                ))
            }
            PatchToolKind::FillFormulaRange => {
                let obj = expect_object(args)?;
                let op = parse_fill_formula_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("在 {range} 填充公式"), op))
            }
            PatchToolKind::StyleRange => {
                let obj = expect_object(args)?;
                let op = parse_style_range_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("设置区域 {range} 样式"), op))
            }
            PatchToolKind::ManageSheet => {
                let obj = expect_object(args)?;
                let op = parse_manage_sheet_op(obj)?;
                let name = req_non_empty_str(obj, "name")?;
                Ok(WorkbookPatch::single(format!("工作表操作：{name}"), op))
            }
            PatchToolKind::DataOperation => {
                let obj = expect_object(args)?;
                let op = parse_data_operation_op(obj)?;
                let range_label =
                    opt_non_empty_str(obj, "range")?.unwrap_or_else(|| "当前选区".to_owned());
                Ok(WorkbookPatch::single(format!("数据操作：{range_label}"), op))
            }
            PatchToolKind::ManageComments => {
                let obj = expect_object(args)?;
                let op = parse_comments_op(obj)?;
                let count = match &op {
                    PatchOp::Comments { ops, .. } => ops.len(),
                    _ => 0,
                };
                Ok(WorkbookPatch::single(format!("处理 {count} 条批注"), op))
            }
            PatchToolKind::ManageChart => {
                let obj = expect_object(args)?;
                let op = parse_chart_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("图表操作：{range}"), op))
            }
            PatchToolKind::ManagePivot => {
                let obj = expect_object(args)?;
                let op = parse_pivot_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("透视表操作：{range}"), op))
            }
            PatchToolKind::SetFilter => {
                let obj = expect_object(args)?;
                let op = parse_filter_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("筛选操作：{range}"), op))
            }
            PatchToolKind::SetConditionalFormat => {
                let obj = expect_object(args)?;
                let op = parse_cf_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("条件格式操作：{range}"), op))
            }
            PatchToolKind::SetValidation => {
                let obj = expect_object(args)?;
                let op = parse_validation_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("数据验证操作：{range}"), op))
            }
            PatchToolKind::EditStructure => {
                let obj = expect_object(args)?;
                let op = parse_structure_op(obj)?;
                let range = req_non_empty_str(obj, "range")?;
                Ok(WorkbookPatch::single(format!("结构变更：{range}"), op))
            }
        }
    }
}

impl ToolRuntime for PatchTool {
    fn name(&self) -> &str {
        match self.kind {
            PatchToolKind::ApplyWorkbookPatch => "apply_workbook_patch",
            PatchToolKind::SetCells => "set_cells",
            PatchToolKind::FillFormulaRange => "fill_formula_range",
            PatchToolKind::StyleRange => "style_range",
            PatchToolKind::ManageSheet => "manage_sheet",
            PatchToolKind::DataOperation => "data_operation",
            PatchToolKind::ManageComments => "manage_comments",
            PatchToolKind::ManageChart => "manage_chart",
            PatchToolKind::ManagePivot => "manage_pivot",
            PatchToolKind::SetFilter => "set_filter",
            PatchToolKind::SetConditionalFormat => "set_conditional_format",
            PatchToolKind::SetValidation => "set_validation",
            PatchToolKind::EditStructure => "edit_structure",
        }
    }

    fn definition(&self) -> ToolDefinition {
        let str_schema = json!({"type": "string"});
        let bool_schema = json!({"type": "boolean"});
        match self.kind {
            PatchToolKind::ApplyWorkbookPatch => ToolDefinition {
                name: "apply_workbook_patch".to_owned(),
                description: "以声明式原子补丁（WorkbookPatch）一次性提交多个工作簿修改：批量单元格/公式/富文本写入、完整区域样式、工作表管理、行高列宽/自动适应/隐藏行列/冻结/视图/页面设置、数据操作（排序/去重/合并/清除/分列/智能填充/查找替换/填空白/分类汇总）、批注、结构与分组、筛选、12类条件格式、数据验证与级联、22种图表、多维透视表与切片器、插图与删图、超链接、超级表、52种形状、迷你图、名称管理器与工作表保护。全部共享统一差异预览、权限预检与单步撤销。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "summary": {"type": "string", "description": "简明中文变更说明"},
                        "ops": {
                            "type": "array",
                            "minItems": 1,
                            "description": "按顺序执行的原子补丁操作列表，每项必须包含 op 字段。常用子字段：layout 支持 0-based row_heights/col_widths（[[idx,px]] 或 [{row|col,px}]）、autofit_cols/autofit_rows、hide_rows/unhide_rows/hide_cols/unhide_cols、freeze（A1 或 null）、view（{show_gridlines,show_headings}）、page_setup；insert_images 支持 items:[{cell,virtual_path,fit:\"contain\"|\"embed\"|\"stretch\",max_dim_px:16..4096}]；hyperlinks 支持 ops:[{action:\"set\"|\"delete\",cell,target?,location?,tooltip?,text?}]；table 支持 range+action(\"create\"|\"update\"|\"convert_to_range\"|\"delete\")（或 spec:{op:...}）；shape 支持 action(\"create\"|\"update\"|\"delete\")+kind(52种形状)+anchor+text/fill_hex/line_hex（或 spec:{op:...}）；sparkline 支持 action(\"create\"|\"clear\")+location_range+source_range+kind（或 spec:{op:...}）；defined_names 支持 ops:[{action:\"define\"|\"update\"|\"remove\",name,formula,scope_sheet?}]；manage_images 支持 action(\"delete\")+index|name|cell（或 spec:{op:...}）；sheet_protection 支持 action(\"protect\"|\"unprotect\")。",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "op": {
                                        "type": "string",
                                        "enum": [
                                            "set_cells", "fill_formula_range", "style_range",
                                            "manage_sheet", "data_operation", "comments",
                                            "structure", "filter", "conditional_format",
                                            "validation", "chart", "pivot", "layout", "insert_images",
                                            "hyperlinks", "table", "shape", "sparkline",
                                            "defined_names", "manage_images", "sheet_protection"
                                        ]
                                    }
                                },
                                "required": ["op"]
                            }
                        }
                    },
                    "required": ["ops"]
                }),
                strict: false,
            },
            PatchToolKind::SetCells => {
                let mut item_props = serde_json::Map::new();
                item_props.insert("cell".into(), str_schema.clone());
                item_props.insert(
                    "value".into(),
                    json!({"description": "数字写入数值，布尔写入逻辑值，字符串按纯文本原样写入，null 清空"}),
                );
                item_props.insert("formula".into(), str_schema.clone());
                item_props.insert("rich_runs".into(), rich_runs_schema());
                insert_style_schema_props(&mut item_props);
                ToolDefinition {
                    name: "set_cells".to_owned(),
                    description: "批量写入单元格值、公式、富文本多色分段（rich_runs）、数字格式或完整单元格样式（底层编译为 WorkbookPatch）。".to_owned(),
                    parameters: json!({
                        "type": "object",
                        "properties": {
                            "sheet": str_schema,
                            "edits": {
                                "type": "array",
                                "minItems": 1,
                                "items": {
                                    "type": "object",
                                    "properties": JsonValue::Object(item_props),
                                    "required": ["cell"]
                                }
                            }
                        },
                        "required": ["edits"]
                    }),
                    strict: false,
                }
            }
            PatchToolKind::FillFormulaRange => ToolDefinition {
                name: "fill_formula_range".to_owned(),
                description: "按相对引用批量填充公式区域（兼容入口，底层编译为 WorkbookPatch）。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "top_left_formula": str_schema,
                        "format": str_schema
                    },
                    "required": ["range", "top_left_formula"]
                }),
                strict: false,
            },
            PatchToolKind::StyleRange => {
                let mut props = serde_json::Map::new();
                props.insert("sheet".into(), str_schema.clone());
                props.insert("range".into(), str_schema.clone());
                insert_style_schema_props(&mut props);
                ToolDefinition {
                    name: "style_range".to_owned(),
                    description: "批量设置单元格区域完整样式：字体名/字号/加粗/斜体/下划线/删除线/上下标/旋转/竖排、背景与图案填充、水平与垂直对齐/换行/缩小填充/缩进、14种线型与独立四边/对角线边框、数字格式及保护标记。".to_owned(),
                    parameters: json!({
                        "type": "object",
                        "properties": JsonValue::Object(props),
                        "required": ["range"]
                    }),
                    strict: false,
                }
            }
            PatchToolKind::ManageSheet => ToolDefinition {
                name: "manage_sheet".to_owned(),
                description: "新建、切换、重命名、删除、复制、移动排序、隐藏/取消隐藏/深度隐藏工作表或设置工作表标签颜色。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "op": {
                            "type": "string",
                            "enum": ["create", "switch", "rename", "delete", "duplicate", "move", "hide", "unhide", "very_hidden", "tab_color"]
                        },
                        "name": str_schema,
                        "new_name": str_schema,
                        "to_index": {"type": "integer", "minimum": 0, "description": "move 目标位置（0-based，或 1-based position）"},
                        "tab_color": {"type": ["string", "null"], "description": "#RRGGBB 或 null 清除标签色"}
                    },
                    "required": ["op", "name"]
                }),
                strict: false,
            },
            PatchToolKind::DataOperation => ToolDefinition {
                name: "data_operation".to_owned(),
                description: "在指定区域执行排序（单列/多列）、标记重复、去重（全列或指定列）、合并与取消合并（同类/整区/跨列/拼接/取消合并并填充）、清除（内容/格式/全部）、分列、智能填充、查找替换、批量填充空白或分类汇总。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "key_column": str_schema,
                        "op": {
                            "type": "string",
                            "enum": [
                                "sort_asc", "sort_desc", "multi_sort",
                                "highlight_duplicates", "deduplicate",
                                "merge_same", "merge_cells", "merge_across", "merge_contents", "unmerge_cells", "unmerge_and_fill",
                                "clear_contents", "clear_formats", "clear_all",
                                "text_to_columns", "flash_fill", "find_replace", "fill_blanks", "subtotal"
                            ]
                        },
                        "has_header": bool_schema,
                        "columns": {"type": "array", "items": {"type": "string"}, "description": "去重比较的工作表列字母，如 [\"B\",\"D\"]；省略则比较整行"},
                        "sort_keys": {
                            "type": "array",
                            "description": "multi_sort 的排序键，按优先级排列",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "col": {"type": "string", "description": "工作表列字母"},
                                    "desc": {"type": "boolean", "description": "true 为降序，默认升序"}
                                },
                                "required": ["col"]
                            }
                        },
                        "separator": str_schema,
                        "delimiter": str_schema,
                        "fixed_widths": {"type": "array", "items": {"type": "integer"}},
                        "destination": str_schema,
                        "find": str_schema,
                        "replace": str_schema,
                        "match_case": bool_schema,
                        "whole_cell": bool_schema,
                        "in_formulas": bool_schema,
                        "fill_mode": {"type": "string", "enum": ["down", "up", "left", "right", "value"]},
                        "fill_value": str_schema,
                        "options": {"type": "object"}
                    },
                    "required": ["op"]
                }),
                strict: false,
            },
            PatchToolKind::ManageComments => ToolDefinition {
                name: "manage_comments".to_owned(),
                description: "批量新建、修改、回复、编辑/删除单条回复、标记已解决/重新打开、固定/取消固定或删除批注与线程会话。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "ops": {
                            "type": "array",
                            "minItems": 1,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "action": {
                                        "type": "string",
                                        "enum": ["set", "reply", "edit_reply", "delete_reply", "resolve", "reopen", "delete", "pin", "unpin"]
                                    },
                                    "cell": str_schema,
                                    "text": str_schema,
                                    "author": str_schema,
                                    "threaded": bool_schema,
                                    "reply_index": {"type": "integer", "minimum": 0}
                                },
                                "required": ["action", "cell"]
                            }
                        }
                    },
                    "required": ["ops"]
                }),
                strict: false,
            },
            PatchToolKind::ManageChart => ToolDefinition {
                name: "manage_chart".to_owned(),
                description: "创建、更新或删除工作表图表与透视图（支持全部 22 种图型、自定义锚点位置大小、副标题、图例、数据标签、坐标轴、配色主题、趋势线、参考线、行列切换与数据源修改）。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "operation": {"type": "string", "enum": ["create", "update", "delete"]},
                        "kind": {
                            "type": "string",
                            "enum": [
                                "column", "column_stacked", "column_stacked_100",
                                "bar", "bar_stacked", "bar_stacked_100",
                                "line", "line_stacked",
                                "area", "area_stacked", "area_stacked_100",
                                "pie", "doughnut", "scatter", "bubble", "radar",
                                "combo", "waterfall", "funnel", "treemap", "histogram", "box_whisker"
                            ]
                        },
                        "title": str_schema,
                        "subtitle": str_schema,
                        "target": str_schema,
                        "anchor": str_schema,
                        "legend": bool_schema,
                        "legend_pos": {"type": "string", "enum": ["top", "bottom", "left", "right", "none"]},
                        "data_labels": {"type": "object"},
                        "x_axis": {"type": "object"},
                        "y_axis": {"type": "object"},
                        "y2_axis": {"type": "object"},
                        "theme": {
                            "type": "string",
                            "enum": ["cellan_modern", "financial", "executive", "morandi", "colorblind_safe", "dark_bi", "monochrome", "office_classic"]
                        },
                        "switch_row_col": bool_schema,
                        "trendline": {"type": ["object", "null"]},
                        "ref_lines": {"type": "array", "items": {"type": "object"}},
                        "source_range": str_schema,
                        "pivot_source": str_schema
                    },
                    "required": ["range", "operation"]
                }),
                strict: false,
            },
            PatchToolKind::ManagePivot => ToolDefinition {
                name: "manage_pivot".to_owned(),
                description: "创建、更新、刷新、添加切片器/时间轴或删除可刷新透视表（支持多行/多列/多筛选/多值字段、日期或数值分组、值显示方式 ShowAs、跨表或新建表输出、布局与样式）。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "operation": {"type": "string", "enum": ["create", "refresh", "update", "add_slicer", "delete"]},
                        "group_column": {"type": "integer", "minimum": 1},
                        "value_column": {"type": "integer", "minimum": 1},
                        "aggregation": {
                            "type": "string",
                            "enum": ["sum", "count", "average", "min", "max", "product", "count_numbers", "stddev", "stddevp", "var", "varp"]
                        },
                        "row_columns": {"type": "array", "items": {"type": ["integer", "object"]}},
                        "col_columns": {"type": "array", "items": {"type": ["integer", "object"]}},
                        "filter_columns": {"type": "array", "items": {"type": ["integer", "object"]}},
                        "values": {"type": "array", "items": {"type": "object"}},
                        "destination": str_schema,
                        "destination_sheet": str_schema,
                        "new_sheet": bool_schema,
                        "name": str_schema,
                        "layout": {"type": "string", "enum": ["compact", "outline", "tabular"]},
                        "subtotals": {"type": "string", "enum": ["bottom", "top", "off"]},
                        "row_grand_totals": bool_schema,
                        "col_grand_totals": bool_schema,
                        "style_name": str_schema,
                        "column": {"type": ["integer", "string"]},
                        "timeline": bool_schema
                    },
                    "required": ["range", "operation"]
                }),
                strict: false,
            },
            PatchToolKind::SetFilter => ToolDefinition {
                name: "set_filter".to_owned(),
                description: "按绝对列字母开启、设置（值集、单/双条件比较、按底色/字色、前/后N项、动态日期/均值）或移除工作表自动筛选。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "operation": {
                            "type": "string",
                            "enum": ["enable", "values", "compare", "color", "top", "dynamic", "clear_column", "remove"]
                        },
                        "column": str_schema,
                        "values": {"type": "array", "items": str_schema},
                        "operator": {
                            "type": "string",
                            "enum": ["equal", "not_equal", "greater", "greater_equal", "less", "less_equal", "contains", "not_contains", "begins", "ends", "between"]
                        },
                        "value": str_schema,
                        "second": str_schema,
                        "operator2": str_schema,
                        "value2": str_schema,
                        "and_op": bool_schema,
                        "fill_hex": {"type": ["string", "null"]},
                        "font_hex": str_schema,
                        "top": bool_schema,
                        "count": {"type": "integer", "minimum": 1},
                        "percent": bool_schema,
                        "dynamic": str_schema
                    },
                    "required": ["range", "operation"]
                }),
                strict: false,
            },
            PatchToolKind::SetConditionalFormat => ToolDefinition {
                name: "set_conditional_format".to_owned(),
                description: "在指定区域（支持整列/整行）添加全部 12 类条件格式（色阶、数据条、图标集、按值比较、文本匹配、日期周期、空/非空、错/无错、重复/唯一、前/后N项、高/低于平均、自定义公式）或清除规则。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "operation": {
                            "type": "string",
                            "enum": [
                                "color_scale", "data_bar", "icon_set",
                                "cell_is", "text_match", "time_period",
                                "blanks", "not_blanks", "errors", "not_errors",
                                "duplicate", "unique", "top", "bottom",
                                "above_average", "below_average", "formula",
                                "clear", "clear_sheet"
                            ]
                        },
                        "low_color": str_schema,
                        "mid_color": str_schema,
                        "high_color": str_schema,
                        "two_color": bool_schema,
                        "neg_color": {"type": ["string", "null"]},
                        "show_value": bool_schema,
                        "set": str_schema,
                        "reverse": bool_schema,
                        "operator": str_schema,
                        "formula1": {"type": "string", "description": "cell_is 的比较值：数字、日期（2026-01-05）或文字（财务）直接写；B1 这样的写法按单元格引用，公式以 = 开头"},
                        "formula2": str_schema,
                        "text": str_schema,
                        "period": str_schema,
                        "n": {"type": "integer", "minimum": 1},
                        "percent": bool_schema,
                        "formula": str_schema,
                        "stop_if_true": bool_schema,
                        "dxf": {"type": "object", "description": "命中时的格式，可用键：fill_hex、font_hex、bold、italic、num_fmt（数字格式）、font（字体名）、border_hex（细边框颜色）"},
                        "fill_hex": str_schema,
                        "font_hex": str_schema,
                        "bold": bool_schema,
                        "italic": bool_schema
                    },
                    "required": ["range", "operation"]
                }),
                strict: false,
            },
            PatchToolKind::SetValidation => ToolDefinition {
                name: "set_validation".to_owned(),
                description: "设置或清除区域（支持整列/整行）的数据验证规则，含输入提示、错误警告、彩色胶囊下拉与多级级联下拉（kind=\"cascade\"）。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "kind": {"type": "string", "enum": ["list", "whole", "decimal", "date", "time", "textLength", "custom", "any", "cascade", "clear"]},
                        "operator": {"type": "string", "enum": ["between", "notBetween", "equal", "notEqual", "greaterThan", "lessThan", "greaterThanOrEqual", "lessThanOrEqual"]},
                        "formula1": str_schema,
                        "formula2": str_schema,
                        "items": {"type": "array", "items": str_schema},
                        "allow_blank": bool_schema,
                        "multi_select": bool_schema,
                        "show_dropdown": bool_schema,
                        "pill_style": bool_schema,
                        "option_colors": {"type": ["object", "array"]},
                        "cascade_clear": bool_schema,
                        "show_prompt": bool_schema,
                        "prompt_title": str_schema,
                        "prompt_msg": str_schema,
                        "show_error": bool_schema,
                        "error_style": {"type": "string", "enum": ["stop", "warning", "information"]},
                        "error_title": str_schema,
                        "error_msg": str_schema,
                        "target_ranges": {"type": "array", "items": str_schema},
                        "source_range": str_schema,
                        "layout": {"type": "string", "enum": ["detail", "grouped"]},
                        "helper_mode": {"type": "string", "enum": ["hidden_sheet", "visible_sheet", "existing_area"]},
                        "helper_sheet": str_schema,
                        "helper_start": {"type": "string", "description": "existing_area 的左上角单元格"},
                        "allow_overwrite": {"type": "boolean", "description": "existing_area 内已有内容时是否允许覆盖，默认 false"}
                    },
                    "required": ["range", "kind"]
                }),
                strict: false,
            },
            PatchToolKind::EditStructure => ToolDefinition {
                name: "edit_structure".to_owned(),
                description: "插入或删除整行/整列、行列大纲分组/取消分组，或局部单元格移位插删，并自动调整关联公式与引用。".to_owned(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "sheet": str_schema,
                        "range": str_schema,
                        "operation": {
                            "type": "string",
                            "enum": [
                                "insert_rows", "delete_rows", "insert_columns", "delete_columns",
                                "group_rows", "ungroup_rows", "group_columns", "ungroup_columns",
                                "shift_cells_right", "shift_cells_down", "shift_cells_left", "shift_cells_up"
                            ]
                        }
                    },
                    "required": ["range", "operation"]
                }),
                strict: false,
            },
        }
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn validate_arguments(&self, args: &JsonValue) -> Result<(), String> {
        self.compile_patch(args).map(|_| ())
    }

    fn assess_approval(
        &self,
        invocation: &ToolInvocation,
        ctx: &ToolExecutionContext<'_>,
    ) -> Result<ApprovalRequirement, String> {
        let mut patch = self.compile_patch(&invocation.arguments)?;
        assess_workbook_patch(&mut patch, ctx)
    }

    fn prepare<'a>(
        &'a self,
        invocation: &'a ToolInvocation,
        ctx: &'a ToolExecutionContext<'_>,
    ) -> Result<PreparedTool<'a>, PreparationError> {
        let mut patch = self
            .compile_patch(&invocation.arguments)
            .map_err(PreparationError::InvalidArguments)?;
        let approval = assess_workbook_patch(&mut patch, ctx)
            .map_err(PreparationError::Preflight)?;
        Ok(PreparedTool {
            approval,
            run: Box::new(move |_| commit_workbook_patch(patch, ctx).map_err(ToolRunError::Failed)),
        })
    }
}

/// Detects whether any `PatchOp::SetCells` edit clears an existing non-blank cell.
///
/// Matches `DataOperation::ClearContents` safety guarantees so clearing non-blank
/// cells via `set_cells(value: null)` or `set_cells(value: "")` cannot silently
/// bypass confirmation in `Auto` mode or under `ApprovalRule::SheetOperation`.
fn patch_clears_existing_non_blank_cells(
    patch: &WorkbookPatch,
    preview: &PatchPreview,
) -> bool {
    if let Some(clear) = preview.clears_non_blank {
        return clear;
    }
    if preview.overwritten_non_blank_cells == 0 {
        return false;
    }
    let mut clear_coords: Vec<(Option<String>, Option<(u32, u32)>)> = Vec::new();
    for op in &patch.ops {
        if let PatchOp::SetCells { sheet, edits } = op {
            for edit in edits {
                let is_clear_value = matches!(edit.value, Some(CellInputValue::Empty))
                    || matches!(&edit.value, Some(CellInputValue::Text(s)) if s.is_empty());
                if is_clear_value
                    && edit.formula.is_none()
                    && edit.embed_image_id.is_none()
                {
                    let coord = edit
                        .coord
                        .or_else(|| crate::parse_a1_ref(&edit.cell.trim().replace('$', "")));
                    clear_coords.push((sheet.clone(), coord));
                }
            }
        }
    }
    if clear_coords.is_empty() {
        return false;
    }
    // If the host preview did not populate cell-level diff samples (e.g. unit-test
    // mock host) or truncated samples at the 512-entry preview cap, fail closed
    // whenever `overwritten_non_blank_cells > 0` and clearing edits exist.
    let all_empty_samples = preview
        .sheet_previews
        .iter()
        .all(|sp| sp.cells.is_empty());
    let any_truncated = preview
        .sheet_previews
        .iter()
        .any(|sp| sp.cells.len() >= 512);
    if all_empty_samples || any_truncated {
        return true;
    }
    for (sheet_opt, coord_opt) in &clear_coords {
        let Some((r, c)) = *coord_opt else {
            return true;
        };
        for sp in &preview.sheet_previews {
            if let Some(target_sheet) = sheet_opt
                && !sp.sheet_name.is_empty()
                && !sp.sheet_name.eq_ignore_ascii_case(target_sheet)
            {
                continue;
            }
            if sp.cells.iter().any(|entry| {
                entry.row == r
                    && entry.col == c
                    && !entry.before.is_empty()
            }) {
                return true;
            }
        }
    }
    false
}

/// Shared approval assessment for `apply_workbook_patch` and all 12 compat adapters.
fn assess_workbook_patch(
    patch: &mut WorkbookPatch,
    ctx: &ToolExecutionContext<'_>,
) -> Result<ApprovalRequirement, String> {
    if patch.is_empty() {
        return Err("补丁操作列表 ops 不能为空".to_owned());
    }
    let env = ctx.host.environment_snapshot()?;
    let caller_pinned_rev = patch.expected_revision.is_some();
    if patch.expected_revision.is_some_and(|rev| rev != env.revision) {
        return Err("补丁指定的工作簿版本已过期，请重新读取后再提交".to_owned());
    }
    resolve_patch_defaults(patch, &env)?;
    patch.expected_revision = Some(env.revision);
    let mut preview: PatchPreview = ctx.host.preview_patch(patch, ctx.cancel)?;
    if preview.captured_revision != env.revision {
        if preview.settled_pending_calc && !caller_pinned_rev {
            patch.expected_revision = Some(preview.captured_revision);
        } else {
            return Err("工作簿在准备预览时已更改，请重新读取后再提交".to_owned());
        }
    }
    let prior_overwrites = ctx.cancel.prior_unconfirmed_overwrites();
    let current_overwrites = preview.overwritten_non_blank_cells;
    let cumulative_overwrites = prior_overwrites.saturating_add(current_overwrites);
    ctx.cancel.note_pending_overwrites(current_overwrites);

    let clears_non_blank = patch_clears_existing_non_blank_cells(patch, &preview);
    let bulk_overwrite =
        current_overwrites > 0 && cumulative_overwrites >= BULK_OVERWRITE_CONFIRM_THRESHOLD;

    let mut risk = patch.max_risk_hint().max(preview.risk);
    if bulk_overwrite && risk < RiskLevel::BulkOrStructural {
        risk = RiskLevel::BulkOrStructural;
    }
    if clears_non_blank && risk < RiskLevel::DestructiveOrExternal {
        risk = RiskLevel::DestructiveOrExternal;
    }

    preview.risk = risk;
    // Formats and rich text change how filled cells look, so they are not "filling blanks".
    let is_pure_cell_or_formula_write = patch.ops.iter().all(|op| match op {
        PatchOp::SetCells { edits, .. } => {
            edits.iter().all(|edit| edit.style.is_empty() && edit.rich_runs.is_none())
        }
        PatchOp::FillFormulaRange { .. } => true,
        _ => false,
    });

    let needs_prompt = match ctx.approval_policy {
        ApprovalPolicy::Never => preview.lifts_sheet_protection,
        ApprovalPolicy::OnRequest => {
            preview.lifts_sheet_protection
                || risk >= RiskLevel::BulkOrStructural
                || bulk_overwrite
                || clears_non_blank
                || preview.requires_private_parts_consent
        }
        ApprovalPolicy::AskEveryMutation => {
            if !ctx.confirm_blank_writes
                && is_pure_cell_or_formula_write
                && risk == RiskLevel::ReversibleWrite
                && current_overwrites == 0
                && !clears_non_blank
                && !preview.requires_private_parts_consent
            {
                false
            } else {
                true
            }
        }
    };

    if !needs_prompt {
        return Ok(ApprovalRequirement::Approved);
    }

    let mut detail_parts = Vec::new();
    if current_overwrites > 0 {
        if prior_overwrites > 0 && bulk_overwrite {
            detail_parts.push(format!(
                "将覆盖 {current_overwrites} 个非空单元格（本轮累计未确认覆盖将达 {cumulative_overwrites} 格）"
            ));
        } else {
            detail_parts.push(format!("将覆盖 {current_overwrites} 个非空单元格"));
        }
    }
    if clears_non_blank {
        detail_parts.push("包含清空已有非空单元格内容的操作".to_owned());
    }
    if preview.requires_private_parts_consent {
        detail_parts.push("涉及工作簿原生 Office 扩展部件修改".to_owned());
    }
    for note in &preview.notes {
        if !note.trim().is_empty() {
            detail_parts.push(note.trim().to_owned());
        }
    }
    let detail = (!detail_parts.is_empty()).then(|| detail_parts.join("；"));

    let suggested_rule = if risk == RiskLevel::ReversibleWrite
        && !bulk_overwrite
        && !clears_non_blank
        && !preview.requires_private_parts_consent
    {
        patch_session_rule(patch, &env, risk)
    } else {
        None
    };

    let summary = if preview.summary.trim().is_empty() {
        patch.summary.clone()
    } else {
        preview.summary.clone()
    };
    let captured_revision = Some(preview.captured_revision);

    Ok(ApprovalRequirement::NeedsApproval {
        risk,
        summary,
        detail,
        suggested_rule,
        preview: Some(preview),
        captured_revision,
    })
}

/// Only homogeneous, narrowly scoped cell operations can share a session grant.
fn patch_session_rule(
    patch: &WorkbookPatch,
    env: &WorkbookEnvSnapshot,
    risk: RiskLevel,
) -> Option<ApprovalRule> {
    let [(_, sheet_identity)] = patch.bound_sheets.as_slice() else {
        return None;
    };
    let first = patch.ops.first()?;
    let category = first.category_name();
    if !matches!(
        first,
        PatchOp::SetCells { .. } | PatchOp::FillFormulaRange { .. } | PatchOp::StyleRange { .. }
    ) || patch.ops.iter().any(|op| op.category_name() != category) {
        return None;
    }
    Some(ApprovalRule::SheetOperation {
        doc_uid: env.revision.doc_uid,
        sheet_identity: *sheet_identity,
        category: category.to_owned(),
        risk,
    })
}

/// Bind implicit targets in execution order exactly once, before preview.
fn resolve_patch_defaults(
    patch: &mut WorkbookPatch,
    env: &WorkbookEnvSnapshot,
) -> Result<(), String> {
    let mut active = env.active_sheet_name.clone();
    let op_count = patch.ops.len();
    patch.bound_sheets.clear();
    for (index, op) in patch.ops.iter_mut().enumerate() {
        let switches = matches!(op, PatchOp::ManageSheet { action: SheetOpKind::Switch, .. });
        let sheet = match op {
            PatchOp::DefinedNames { .. } => continue,
            PatchOp::ManageSheet { action, name, .. } => {
                match action {
                    SheetOpKind::Switch | SheetOpKind::TabColor => {}
                    SheetOpKind::Create
                    | SheetOpKind::Rename
                    | SheetOpKind::Delete
                    | SheetOpKind::Duplicate
                    | SheetOpKind::Move
                    | SheetOpKind::Hide
                    | SheetOpKind::Unhide
                    | SheetOpKind::VeryHidden
                        if index + 1 < op_count =>
                    {
                        return Err("工作表结构变更后请另行提交后续操作，以便重新预览".to_owned());
                    }
                    SheetOpKind::Create => continue,
                    _ => {}
                }
                name
            }
            PatchOp::SetCells { sheet, .. }
            | PatchOp::FillFormulaRange { sheet, .. }
            | PatchOp::StyleRange { sheet, .. }
            | PatchOp::DataOperation { sheet, .. }
            | PatchOp::Comments { sheet, .. }
            | PatchOp::Layout { sheet, .. }
            | PatchOp::InsertImages { sheet, .. }
            | PatchOp::Hyperlinks { sheet, .. }
            | PatchOp::Table { sheet, .. }
            | PatchOp::Shape { sheet, .. }
            | PatchOp::Sparkline { sheet, .. }
            | PatchOp::ManageImages { sheet, .. }
            | PatchOp::SheetProtection { sheet, .. } => sheet.get_or_insert_with(|| active.clone()),
            PatchOp::Structure { sheet, .. }
            | PatchOp::Filter { sheet, .. }
            | PatchOp::ConditionalFormat { sheet, .. }
            | PatchOp::Validation { sheet, .. }
            | PatchOp::Chart { sheet, .. }
            | PatchOp::Pivot { sheet, .. } => sheet,
        };
        if sheet.is_empty() {
            if active.is_empty() {
                return Err("无法确定当前活动工作表，请显式指定 sheet".to_owned());
            }
            sheet.clone_from(&active);
        }
        let resolved = sheet_ref::find(env.sheet_metas.iter().map(|meta| meta.name.as_str()), sheet)
            .map(|i| (&env.sheet_metas[i].name, env.sheet_metas[i].identity))
            .or_else(|| {
                sheet
                    .eq_ignore_ascii_case(&env.active_sheet_name)
                    .then_some((&env.active_sheet_name, env.active_sheet_identity))
            });
        let on_initial_sheet = resolved.is_some_and(|(name, _)| *name == env.active_sheet_name);
        if let Some((canonical, identity)) = resolved {
            // 后面的预览和提交都按实际名称找表。
            sheet.clone_from(canonical);
            if switches {
                active.clone_from(canonical);
            }
            if !patch.bound_sheets.iter().any(|(_, id)| *id == identity) {
                patch.bound_sheets.push((canonical.clone(), identity));
            }
        } else if !matches!(op, PatchOp::ManageSheet { action: SheetOpKind::Rename, .. }) {
            return Err("未找到目标工作表，请重新读取后再提交".to_owned());
        }
        if let PatchOp::DataOperation { range, action, .. } = op
            && range.trim().is_empty()
            && *action != DataOpKind::FindReplace
        {
            if !on_initial_sheet || env.selection_a1.trim().is_empty() {
                return Err("无法确定目标工作表的选区，请显式指定 range".to_owned());
            }
            range.clone_from(&env.selection_a1);
        }
        // Fix the cells now. The user may select others before approving.
        if let PatchOp::Table { range, spec, .. } = op
            && range.trim().is_empty()
        {
            let creates = super::patch::spec_action(spec)?.as_deref() == Some("create");
            let named = ["table_name", "name"]
                .iter()
                .any(|key| spec[*key].as_str().is_some_and(|name| !name.trim().is_empty()));
            if creates || !named {
                if on_initial_sheet && !env.selection_a1.trim().is_empty() {
                    range.clone_from(&env.selection_a1);
                } else {
                    return Err(if creates {
                        "无法确定目标工作表的选区，请显式指定 range"
                    } else {
                        "请用 table_name 或 range 指定要修改的超级表"
                    }
                    .to_owned());
                }
            }
        }
    }
    Ok(())
}

/// Shared atomic commit + collaboration receipt handling for all patch tools.
fn commit_workbook_patch(
    patch: WorkbookPatch,
    ctx: &ToolExecutionContext<'_>,
) -> Result<ToolExecutionResult, String> {
    let initial_receipt = ctx.host.commit_patch(patch, ctx.cancel)?;
    let receipt = settle_room_receipt(initial_receipt, ctx)?;
    match receipt {
        Ok(receipt) => Ok(receipt_to_tool_result(receipt)),
        Err(reason) => Ok(ToolExecutionResult::failure(
            format!("协作房间拒绝了本次修改：{reason}"),
            "room_rejected",
            reason,
        )),
    }
}

fn settle_room_receipt(
    receipt: PatchCommitReceipt,
    ctx: &ToolExecutionContext<'_>,
) -> Result<Result<PatchCommitReceipt, String>, String> {
    match receipt.collab {
        CollabDeliveryStatus::PendingRoomEcho { room_tx_id, kind } => {
            let settled = ctx.host.await_room_receipt(room_tx_id, kind, ctx.cancel)?;
            match settled.collab {
                CollabDeliveryStatus::RejectedByRoom { reason } => Ok(Err(reason)),
                _ => Ok(Ok(settled)),
            }
        }
        CollabDeliveryStatus::RejectedByRoom { reason } => Ok(Err(reason)),
        CollabDeliveryStatus::LocalCommitted | CollabDeliveryStatus::ConfirmedByHost { .. } => {
            Ok(Ok(receipt))
        }
    }
}

fn receipt_to_tool_result(receipt: PatchCommitReceipt) -> ToolExecutionResult {
    let mut output = json!({
        "ok": true,
        "summary": receipt.summary,
        "mutated_workbook": receipt.mutated_workbook,
        "sheet": receipt.active_sheet,
        "active_sheet": receipt.active_sheet,
        "revision_after": receipt.revision_after,
        "stats": receipt.stats,
        "collab": receipt.collab,
        "undo_ids": receipt.undo_ids,
        "details": receipt.details,
    });
    // Lift structured detail fields (e.g. `samples`, `written`, `errors`) to top level
    // without overwriting envelope keys so models and tests can read them directly.
    if let (Some(out_map), Some(detail_map)) = (
        output.as_object_mut(),
        receipt.details.as_object(),
    ) {
        for (k, v) in detail_map {
            if !out_map.contains_key(k) {
                out_map.insert(k.clone(), v.clone());
            }
        }
    }
    ToolExecutionResult {
        ok: true,
        output,
        summary: receipt.summary,
        undo_ids: receipt.undo_ids,
        exported_files: Vec::new(),
        mutated_workbook: receipt.mutated_workbook,
        warnings: Vec::new(),
    }
}

// ============================================================================
// Sandboxed `run_python` Tool (Concise Schema + Declarative Slice)
// ============================================================================

struct RunPythonTool;

impl RunPythonTool {
    fn reject_legacy_repeat(obj: &serde_json::Map<String, JsonValue>) -> Result<(), String> {
        if obj.contains_key("repeat") {
            return Err(
                "run_python 不支持参数 `repeat`；声明式分批执行请改用 `slice` 参数（例如 {\"total\": 1000, \"batch_size\": 100, \"mode\": \"workbook\"}）"
                    .to_owned(),
            );
        }
        Ok(())
    }

    fn parse_request(
        args: &JsonValue,
        ctx: &ToolExecutionContext<'_>,
    ) -> Result<CodeExecRequest, String> {
        let obj = expect_object(args)?;
        Self::reject_legacy_repeat(obj)?;
        let code = req_non_empty_str(obj, "code")?;
        let summary = req_non_empty_str(obj, "summary")?;

        let backend = match opt_non_empty_str(obj, "backend")?.as_deref() {
            None | Some("monty") => SandboxBackendKind::Monty,
            Some("os_python") => SandboxBackendKind::OsPython,
            Some(other) => {
                return Err(format!(
                    "backend 仅支持 monty 或 os_python，收到：{other}"
                ));
            }
        };

        let slice = match obj.get("slice") {
            None | Some(JsonValue::Null) => None,
            Some(val) => Some(parse_slice_spec(val)?),
        };

        let allow_workbook_writes = opt_bool(obj, "allow_workbook_writes")?.unwrap_or(true);
        let explicit_export = opt_bool(obj, "allow_disk_exports")?;
        let slice_is_export = slice
            .as_ref()
            .is_some_and(|s| s.mode == SliceMode::Export);
        let allow_disk_exports = match (explicit_export, slice_is_export) {
            (Some(false), true) => {
                return Err(
                    "slice.mode 为 export 时不能将 allow_disk_exports 设为 false".to_owned(),
                );
            }
            (Some(flag), _) => flag,
            (None, true) => true,
            (None, false) => script_requests_disk_export(&code),
        };

        let warm_session = opt_bool(obj, "warm_session")?.unwrap_or(true);
        let timeout_ms = opt_u64(obj, "timeout_ms")?;
        if timeout_ms == Some(0) {
            return Err("timeout_ms 必须大于 0".to_owned());
        }

        // Only mount output_dir into the backend request when disk export is
        // explicitly requested AND authorized on the session context.
        let output_dir = if allow_disk_exports {
            ctx.output_dir.map(Path::to_path_buf)
        } else {
            None
        };

        Ok(CodeExecRequest {
            expected_revision: None,
            code,
            summary,
            backend,
            mounts: ctx.mounts.to_vec(),
            output_dir,
            slice,
            warm_session,
            allow_workbook_writes,
            allow_disk_exports,
            timeout_ms,
            max_memory_bytes: None,
        })
    }
}

/// Detects whether a Python script invokes a disk-exporting host API
/// (`export_new_xlsx`, `export_filtered_xlsx`, `export_sheet_image`, or
/// `combine_tables`/`reconcile_ledgers` with a non-`None` `report` target).
/// Intentionally does NOT trigger on read-only probes such as `list_files('/output')`.
fn script_requests_disk_export(code: &str) -> bool {
    use ruff_python_ast::visitor::{Visitor, walk_expr, walk_stmt};
    use ruff_python_ast::{Expr, ExprCall};

    struct ExportFinder {
        found: bool,
    }

    impl ExportFinder {
        fn is_non_none(expr: &Expr) -> bool {
            !matches!(expr, Expr::NoneLiteral(_))
        }

        fn inspect_call(&mut self, call: &ExprCall) {
            if let Expr::Name(name) = call.func.as_ref() {
                match name.id.as_str() {
                    "export_new_xlsx" | "export_filtered_xlsx" | "export_sheet_image" => {
                        self.found = true;
                        return;
                    }
                    "combine_tables" => {
                        let has_pos = call
                            .arguments
                            .args
                            .get(1)
                            .is_some_and(Self::is_non_none);
                        let has_kw = call.arguments.keywords.iter().any(|kw| {
                            kw.arg.as_ref().is_some_and(|id| id.as_str() == "report")
                                && Self::is_non_none(&kw.value)
                        });
                        if has_pos || has_kw {
                            self.found = true;
                            return;
                        }
                    }
                    "reconcile_ledgers" => {
                        let has_pos = call
                            .arguments
                            .args
                            .get(3)
                            .is_some_and(Self::is_non_none);
                        let has_kw = call.arguments.keywords.iter().any(|kw| {
                            kw.arg.as_ref().is_some_and(|id| id.as_str() == "report")
                                && Self::is_non_none(&kw.value)
                        });
                        if has_pos || has_kw {
                            self.found = true;
                            return;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    impl<'a> Visitor<'a> for ExportFinder {
        fn visit_expr(&mut self, expr: &'a Expr) {
            if self.found {
                return;
            }
            if let Expr::Call(call) = expr {
                self.inspect_call(call);
                if self.found {
                    return;
                }
            }
            walk_expr(self, expr);
        }

        fn visit_stmt(&mut self, stmt: &'a ruff_python_ast::Stmt) {
            if self.found {
                return;
            }
            walk_stmt(self, stmt);
        }
    }

    if let Ok(parsed) = ruff_python_parser::parse_module(code) {
        let mut finder = ExportFinder { found: false };
        for stmt in &parsed.syntax().body {
            finder.visit_stmt(stmt);
            if finder.found {
                return true;
            }
        }
        return false;
    }

    // Fallback for scripts with syntax errors before preflight runs:
    const DIRECT_EXPORTS: &[&str] = &[
        "export_new_xlsx",
        "export_filtered_xlsx",
        "export_sheet_image",
    ];
    DIRECT_EXPORTS.iter().any(|name| code.contains(name))
}

impl ToolRuntime for RunPythonTool {
    fn name(&self) -> &str {
        "run_python"
    }

    fn source(&self) -> ToolSource {
        ToolSource::PythonSandbox
    }

    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "run_python".to_owned(),
            description: concat!(
                "在隔离 Python 沙箱中执行数据处理、跨表核销、批量插图或新建导出脚本（热会话保留变量，工作簿写入通过暂存补丁原子提交并支持一键撤销）。",
                "挂载文件位于只读 /files 或 /input，新建导出仅通过宿主函数写入 /output（不可覆盖）。",
                "常用宿主函数：wb_set_cells、wb_insert_images（支持 fit=\"contain\" / fit=\"embed\" / fit=\"stretch\"）、export_new_xlsx(rel_path, sheets_data)、export_filtered_xlsx(rel_path, row_indices, sheet=None, header_rows=1, include_images=True, values_only=False)。",
                "复杂批量任务可传 slice 参数由后端自动分片并回报进度；专业财务对账、多表汇总、批量插图与分组拆分请先调用 load_skill 获取操作手册。"
            )
            .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string", "description": "Python 3 脚本源码"},
                    "summary": {"type": "string", "description": "简明中文说明脚本读取来源、写入目标或导出文件"},
                    "backend": {
                        "type": "string",
                        "enum": ["monty", "os_python"],
                        "description": "执行引擎，默认 monty（内置零依赖沙箱）"
                    },
                    "allow_workbook_writes": {
                        "type": "boolean",
                        "description": "是否允许修改当前工作簿（纯只读分析建议设为 false）"
                    },
                    "allow_disk_exports": {
                        "type": "boolean",
                        "description": "是否允许向已授权 /output 目录新建导出文件（仅新建，不可覆盖）"
                    },
                    "warm_session": {
                        "type": "boolean",
                        "description": "是否复用热会话变量（默认 true）"
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "可选单次执行超时（毫秒）"
                    },
                    "slice": {
                        "type": "object",
                        "description": "可选声明式分批参数，由后端自动注入 0-based batch_start / batch_end 并按批次提交与回报进度",
                        "properties": {
                            "total": {"type": "integer", "minimum": 1, "maximum": 1_000_000},
                            "batch_size": {"type": "integer", "minimum": 1, "maximum": 10_000},
                            "mode": {"type": "string", "enum": ["workbook", "export"]},
                            "unit": {"type": "string"},
                            "bytes_per_item": {"type": "integer", "minimum": 0}
                        },
                        "required": ["total", "batch_size"]
                    }
                },
                "required": ["code", "summary"]
            }),
            strict: false,
        }
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn validate_arguments(&self, args: &JsonValue) -> Result<(), String> {
        let obj = expect_object(args)?;
        Self::reject_legacy_repeat(obj)?;
        let _ = req_non_empty_str(obj, "code")?;
        let _ = req_non_empty_str(obj, "summary")?;
        if let Some(backend) = opt_non_empty_str(obj, "backend")?
            && !matches!(backend.as_str(), "monty" | "os_python")
        {
            return Err(format!("无效 backend：{backend}"));
        }
        let slice = match obj.get("slice") {
            None | Some(JsonValue::Null) => None,
            Some(val) => Some(parse_slice_spec(val)?),
        };
        let explicit_export = opt_bool(obj, "allow_disk_exports")?;
        let _ = opt_bool(obj, "allow_workbook_writes")?;
        let _ = opt_bool(obj, "warm_session")?;
        if opt_u64(obj, "timeout_ms")? == Some(0) {
            return Err("timeout_ms 必须大于 0".to_owned());
        }
        if explicit_export == Some(false)
            && slice
                .as_ref()
                .is_some_and(|s| s.mode == SliceMode::Export)
        {
            return Err("slice.mode 为 export 时不能将 allow_disk_exports 设为 false".to_owned());
        }
        Ok(())
    }

    fn assess_approval(
        &self,
        invocation: &ToolInvocation,
        ctx: &ToolExecutionContext<'_>,
    ) -> Result<ApprovalRequirement, String> {
        self.prepare(invocation, ctx)
            .map(|plan| plan.approval)
            .map_err(|e| match e {
                PreparationError::InvalidArguments(err) | PreparationError::Preflight(err) => err,
            })
    }

    fn prepare<'a>(
        &'a self,
        invocation: &'a ToolInvocation,
        ctx: &'a ToolExecutionContext<'_>,
    ) -> Result<PreparedTool<'a>, PreparationError> {
        let mut req = Self::parse_request(&invocation.arguments, ctx)
            .map_err(PreparationError::InvalidArguments)?;
        if ctx.code_backend.is_some_and(|b| b.kind() == SandboxBackendKind::OsPython) {
            req.backend = SandboxBackendKind::OsPython;
        }
        let env = ctx.host.environment_snapshot().map_err(PreparationError::Preflight)?;
        let revision = env.revision;
        req.expected_revision = Some(revision);
        let approval = Self::assess_request(&req, ctx, env)
            .map_err(PreparationError::Preflight)?;
        Ok(PreparedTool {
            approval,
            run: Box::new(move |prompter| {
                Self::execute_request(req, ctx, revision, invocation, prompter)
            }),
        })
    }
}

impl RunPythonTool {
    fn assess_request(
        req: &CodeExecRequest,
        ctx: &ToolExecutionContext<'_>,
        env: WorkbookEnvSnapshot,
    ) -> Result<ApprovalRequirement, String> {
        let Some(backend) = ctx.code_backend else {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "当前会话未配置 Python 沙箱执行后端".to_owned(),
            });
        };

        // Real structural export policy check (never fragile substring matching).
        if req.allow_disk_exports && ctx.output_dir.is_none() {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "脚本请求向 /output 导出文件，但当前会话尚未授权输出目录；请先请用户选择输出目录。"
                    .to_owned(),
            });
        }

        // Always run side-effect-free contextual preflight (syntax, imports, host-call
        // coordinates/kwargs, sheet names, mounted files, slice bounds) before prompting.
        let sheet_names = if env.sheet_metas.is_empty() {
            vec![env.active_sheet_name]
        } else {
            env.sheet_metas.into_iter().map(|m| m.name).collect()
        };
        backend.preflight_with_context(req, &sheet_names, ctx.cancel)?;
        if ctx.host.current_revision()? != env.revision {
            return Err("Python 预检期间工作簿已变更，请重新读取后再运行".to_owned());
        }

        let risk = if req.backend == SandboxBackendKind::OsPython || req.allow_disk_exports {
            RiskLevel::DestructiveOrExternal
        } else if req.allow_workbook_writes && req.slice.is_some() {
            // Slices commit separately. Ask before the first possible write.
            RiskLevel::BulkOrStructural
        } else if req.allow_workbook_writes {
            RiskLevel::ReversibleWrite
        } else {
            RiskLevel::ReadOnly
        };

        let needs_prompt = match ctx.approval_policy {
            ApprovalPolicy::Never => false,
            ApprovalPolicy::OnRequest => risk >= RiskLevel::BulkOrStructural,
            ApprovalPolicy::AskEveryMutation => true,
        };

        if !needs_prompt {
            return Ok(ApprovalRequirement::Approved);
        }

        // A script with workbook write capability can select its targets dynamically.
        // An export-directory grant cannot also authorize arbitrary workbook writes.
        let suggested_rule = if req.backend == SandboxBackendKind::OsPython || req.allow_workbook_writes {
            None
        } else if req.allow_disk_exports {
            ctx.output_dir.map(|dir| ApprovalRule::SandboxExportDir {
                output_dir: dir.to_path_buf(),
            })
        } else {
            Some(ApprovalRule::Custom {
                key: "run_python:readonly".to_owned(),
            })
        };

        let mut detail_parts = vec![format!(
            "引擎：{}",
            match req.backend {
                SandboxBackendKind::Monty => "内置 Monty 沙箱",
                SandboxBackendKind::OsPython => {
                    "本机隔离 Python（Windows AppContainer 零能力沙箱 + Job Object + IPC 边界）"
                }
            }
        )];
        if req.allow_disk_exports {
            detail_parts.push("允许向 /output 仅新建导出文件".to_owned());
        }
        if req.allow_workbook_writes {
            detail_parts.push("允许表内暂存写入（支持一键撤销）".to_owned());
        } else if !req.allow_disk_exports {
            detail_parts.push(match req.backend {
                SandboxBackendKind::Monty => "只读分析（不修改工作簿，不写外盘）".to_owned(),
                SandboxBackendKind::OsPython => {
                    "只读分析（AppContainer 零网络能力 + 临时目录隔离，不修改工作簿，不写外盘）"
                        .to_owned()
                }
            });
        }
        if let Some(ref slice) = req.slice {
            detail_parts.push(format!(
                "分批调度：共 {} 项，每批 {} 项",
                slice.total, slice.batch_size
            ));
            if req.allow_workbook_writes && slice.mode == SliceMode::Workbook {
                detail_parts.push("每批单独提交，可能累计覆盖大量已有内容，停止时已提交的批次会保留".to_owned());
            }
        }

        Ok(ApprovalRequirement::NeedsApproval {
            risk,
            summary: req.summary.clone(),
            detail: Some(detail_parts.join("；")),
            suggested_rule,
            preview: None,
            captured_revision: Some(env.revision),
        })
    }

    fn execute_request(
        req: CodeExecRequest,
        ctx: &ToolExecutionContext<'_>,
        expected_rev: WorkbookRevision,
        invocation: &ToolInvocation,
        prompter: &dyn ApprovalPrompter,
    ) -> Result<ToolExecutionResult, ToolRunError> {
        let Some(backend) = ctx.code_backend else {
            return Ok(ToolExecutionResult::failure(
                "Python 沙箱不可用",
                "backend_unavailable",
                "当前会话未配置 Python 沙箱执行后端",
            ));
        };

        if req.allow_disk_exports && ctx.output_dir.is_none() {
            return Ok(ToolExecutionResult::failure(
                "未授权 /output 导出目录",
                "export_dir_unauthorized",
                "脚本请求向 /output 导出文件，但当前会话未授权输出目录",
            ));
        }

        if ctx.host.current_revision()? != expected_rev {
            return Err(ToolRunError::Failed("执行 Python 前工作簿已变更，请重新读取后再运行".to_owned()));
        }
        // Only unsliced, workbook-only Monty writes run automatically under OnRequest.
        let inspect_staged_writes = ctx.approval_policy == ApprovalPolicy::OnRequest
            && req.backend == SandboxBackendKind::Monty
            && !req.allow_disk_exports
            && req.slice.is_none();
        let allow_workbook_writes = req.allow_workbook_writes;
        let summary_label = req.summary.clone();
        let mut progress_cb = |ev| {
            if let Some(sink) = ctx.progress_sink {
                sink(ev);
            }
        };

        let outcome = backend.execute(req, ctx.host, ctx.cancel, &mut progress_cb)?;

        let mut undo_ids = Vec::new();
        let mut mutated_workbook = false;
        let mut commit_json = JsonValue::Null;

        match (outcome.ok, outcome.staged_patch) {
            (true, Some(staged_patch)) => {
                if !allow_workbook_writes {
                    backend.reset_session();
                    return Err(ToolRunError::Failed("只读 Python 脚本不能提交工作簿补丁".to_owned()));
                }
                let count = staged_patch.overwritten_non_blank_cells;
                let cleared = staged_patch.cleared_non_blank_cells;
                let prior = ctx.cancel.prior_unconfirmed_overwrites();
                let cumulative = prior.saturating_add(count);
                ctx.cancel.note_pending_overwrites(count);
                let needs_bulk_confirm =
                    count > 0 && cumulative >= BULK_OVERWRITE_CONFIRM_THRESHOLD;
                let needs_clear_confirm = cleared > 0;
                if inspect_staged_writes && (needs_bulk_confirm || needs_clear_confirm) {
                    let confirm = || -> Result<(), ToolRunError> {
                        ctx.cancel.check()?;
                        if ctx.host.current_revision()? != expected_rev {
                            return Err(ToolRunError::Failed("Python 暂存修改已过期，请重新读取".to_owned()));
                        }
                        let (risk, summary) = if needs_clear_confirm {
                            (
                                RiskLevel::DestructiveOrExternal,
                                if needs_bulk_confirm {
                                    format!(
                                        "Python 脚本将清空 {cleared} 个非空单元格，并累计覆盖 {cumulative} 个非空单元格"
                                    )
                                } else {
                                    format!("Python 脚本将清空 {cleared} 个已有非空单元格")
                                },
                            )
                        } else if prior > 0 {
                            (
                                RiskLevel::BulkOrStructural,
                                format!(
                                    "Python 脚本将覆盖 {count} 个非空单元格（本轮累计未确认覆盖将达 {cumulative} 格）"
                                ),
                            )
                        } else {
                            (
                                RiskLevel::BulkOrStructural,
                                format!("Python 脚本将覆盖 {count} 个非空单元格"),
                            )
                        };
                        let decision = prompter.request_approval(ApprovalRequest {
                            approval_id: prompter.next_approval_id(),
                            turn_id: invocation.turn_id,
                            call_id: invocation.call_id.clone(),
                            tool_name: invocation.name.clone(),
                            risk,
                            summary,
                            detail: Some(staged_patch.summary_lines.join("；")),
                            suggested_session_rule: None,
                            preview: None,
                            captured_revision: Some(expected_rev),
                        })?;
                        ctx.cancel.check()?;
                        if let ApprovalDecision::Deny { reason } = decision {
                            return Err(ToolRunError::Denied(reason));
                        }
                        ctx.cancel.mark_tool_explicitly_approved();
                        Ok(())
                    };
                    if let Err(err) = confirm() {
                        backend.reset_session();
                        return Err(err);
                    }
                }
                let initial_receipt = match ctx.host.commit_staged_sandbox_patch(
                    staged_patch, Some(expected_rev), ctx.cancel,
                ) {
                    Ok(receipt) => receipt,
                    Err(err) if !outcome.exported_files.is_empty() => {
                        let mut result = ToolExecutionResult::failure(
                            "Python 暂存修改提交失败，已保留导出文件记录",
                            "commit_failed",
                            err,
                        );
                        result.output["exported_files"] = model_facing_exported_files(&outcome.exported_files);
                        result.output["hint"] = json!("请核对已生成的文件，不要重复导出。");
                        result.exported_files = outcome.exported_files;
                        return Ok(result);
                    }
                    Err(err) => return Err(err.into()),
                };
                match settle_room_receipt(initial_receipt, ctx)? {
                    Ok(receipt) => {
                        undo_ids = receipt.undo_ids.clone();
                        mutated_workbook = receipt.mutated_workbook;
                        commit_json = json!({
                            "summary": receipt.summary,
                            "mutated_workbook": receipt.mutated_workbook,
                            "active_sheet": receipt.active_sheet,
                            "revision_after": receipt.revision_after,
                            "stats": receipt.stats,
                            "collab": receipt.collab,
                            "undo_ids": receipt.undo_ids,
                        });
                    }
                    Err(reason) => {
                        let model_exports = model_facing_exported_files(&outcome.exported_files);
                        return Ok(ToolExecutionResult {
                            ok: false,
                            output: json!({
                                "ok": false,
                                "error_code": "room_rejected",
                                "error": reason,
                                "exported_files": model_exports,
                                "session_reset": outcome.session_reset,
                            }),
                            summary: format!("协作房间拒绝提交 Python 暂存修改：{reason}"),
                            undo_ids: Vec::new(),
                            exported_files: outcome.exported_files,
                            mutated_workbook: false,
                            warnings: Vec::new(),
                        });
                    }
                }
            }
            (_, None) => {
                if let Some(ids) = outcome
                    .extra_metadata
                    .get("committed_undo_ids")
                    .and_then(JsonValue::as_array)
                {
                    undo_ids = ids.iter().filter_map(JsonValue::as_u64).collect();
                    mutated_workbook = !undo_ids.is_empty()
                        || outcome
                            .slice_report
                            .as_ref()
                            .is_some_and(|report| report["mutated_workbook"] == true);
                }
            }
            (false, Some(_)) => {}
        }

        let summary = if outcome.ok {
            format!("Python 脚本执行完成：{summary_label}")
        } else if mutated_workbook {
            format!(
                "Python 部分已写入，执行中止：{}",
                outcome.error.as_deref().unwrap_or(&summary_label)
            )
        } else if let Some(ref err) = outcome.error {
            format!("Python 脚本执行失败：{err}")
        } else {
            format!("Python 脚本执行失败：{summary_label}")
        };

        let resolved_hint = outcome.steering_hint.clone().or_else(|| {
            outcome
                .error
                .as_deref()
                .and_then(crate::ai_agent::sandbox_error_steering_hint)
                .map(str::to_owned)
        });
        let mut warnings = Vec::new();
        let model_exports = model_facing_exported_files(&outcome.exported_files);
        let mut output = json!({
            "ok": outcome.ok,
            "value": outcome.value,
            "stdout": outcome.stdout,
            "error": outcome.error,
            "error_code": outcome.error_code,
            "hint": resolved_hint,
            "steering_hint": resolved_hint,
            "elapsed_ms": outcome.elapsed_ms,
            "host_elapsed_ms": outcome.host_elapsed_ms,
            "session_reset": outcome.session_reset,
            "exported_files": model_exports,
            "slice_report": outcome.slice_report,
            "commit": commit_json,
            "extra_metadata": outcome.extra_metadata,
        });
        if let Some(obj) = output.as_object_mut() {
            for key in [
                "stats",
                "business_check",
                "ledger_check",
                "combine_check",
                "file_check",
            ] {
                if let Some(val) = outcome.extra_metadata.get(key)
                    && !val.is_null()
                {
                    obj.insert(key.to_owned(), val.clone());
                }
            }
            if outcome
                .extra_metadata
                .get("business_check")
                .and_then(|v| v.get("stale"))
                .and_then(JsonValue::as_bool)
                == Some(true)
            {
                obj.insert(
                    "business_hint".to_owned(),
                    json!("核对后工作簿有修改，原结论只适用于写入前，请重算后重新核对"),
                );
            }
            if let Some(warn) = outcome
                .extra_metadata
                .get("list_files_warning")
                .and_then(JsonValue::as_str)
                && !warn.is_empty()
            {
                warnings.push(warn.to_owned());
                obj.insert("warnings".to_owned(), json!([warn]));
            }
        }

        Ok(ToolExecutionResult {
            ok: outcome.ok,
            output,
            summary,
            undo_ids,
            exported_files: outcome.exported_files,
            mutated_workbook,
            warnings,
        })
    }
}

/// Projects exported file records to a model-safe JSON array containing ONLY
/// virtual path, display name, and byte length (never local `host_path`).
fn model_facing_exported_files(files: &[ExportedFileRecord]) -> JsonValue {
    JsonValue::Array(
        files
            .iter()
            .map(|f| {
                json!({
                    "virtual_path": f.virtual_path,
                    "display_name": f.display_name,
                    "bytes_written": f.bytes_written,
                })
            })
            .collect(),
    )
}

// ============================================================================
// Declarative WorkbookPatch Parsing Helpers (Canonical + Ergonomic Flat JSON)
// ============================================================================

fn parse_workbook_patch(args: &JsonValue) -> Result<WorkbookPatch, String> {
    let obj = expect_object(args)?;
    let ops_arr = obj
        .get("ops")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "缺少必填数组参数 ops".to_owned())?;
    if ops_arr.is_empty() {
        return Err("ops 不能为空".to_owned());
    }
    if ops_arr.len() > super::patch::MAX_PATCH_OPS {
        return Err(format!(
            "单个补丁最多包含 {} 项操作（当前 {} 项），请拆分为多次提交",
            super::patch::MAX_PATCH_OPS,
            ops_arr.len()
        ));
    }

    let mut ops = Vec::with_capacity(ops_arr.len());
    let mut total_set_cells = 0usize;
    for (idx, item) in ops_arr.iter().enumerate() {
        let op = parse_patch_op(item).map_err(|e| format!("ops[{}] 无效：{e}", idx))?;
        if let PatchOp::SetCells { edits, .. } = &op {
            total_set_cells = total_set_cells.saturating_add(edits.len());
            if total_set_cells > super::patch::MAX_PATCH_SET_CELLS {
                return Err(format!(
                    "单个补丁最多写入 {} 个单元格（当前至少 {} 个），请拆分为多次提交",
                    super::patch::MAX_PATCH_SET_CELLS,
                    total_set_cells
                ));
            }
        }
        ops.push(op);
    }

    let summary = opt_non_empty_str(obj, "summary")?.unwrap_or_else(|| {
        if ops.len() == 1 {
            format!("执行工作簿补丁（{}）", ops[0].category_name())
        } else {
            format!("执行复合工作簿补丁（{} 项操作）", ops.len())
        }
    });

    Ok(WorkbookPatch {
        summary,
        ops,
        expected_revision: None,
        bound_sheets: Vec::new(),
    })
}

fn rich_runs_schema() -> JsonValue {
    json!({
        "type": "array",
        "description": "单元格内字符级多色/多样式富文本分段（与 formula 互斥），每段含 text 及可选 color_hex/bold/italic/underline/strikethrough/vert_align/size/font",
        "items": {
            "type": "object",
            "properties": {
                "text": {"type": "string"},
                "color_hex": {"type": "string"},
                "bold": {"type": "boolean"},
                "italic": {"type": "boolean"},
                "underline": {"type": "boolean"},
                "strikethrough": {"type": "boolean"},
                "vert_align": {"type": "string", "enum": ["normal", "superscript", "subscript"]},
                "size": {"type": "number", "minimum": 1, "maximum": 409},
                "font": {"type": "string"}
            },
            "required": ["text"]
        }
    })
}

fn insert_style_schema_props(props: &mut serde_json::Map<String, JsonValue>) {
    let str_schema = json!({"type": "string"});
    let bool_schema = json!({"type": "boolean"});
    for (k, v) in [
        ("format", json!({"type": "string", "description": "数字格式代码；恢复常规用 General"})),
        ("font", str_schema.clone()),
        ("size", json!({"type": "number", "minimum": 0, "maximum": 409})),
        ("fill_hex", json!({"type": ["string", "null"]})),
        ("fill_pattern", json!({"description": "图案填充 {kind, fg_hex} 或 null/\"none\" 清除"})),
        ("font_hex", str_schema.clone()),
        ("bold", bool_schema.clone()),
        ("italic", bool_schema.clone()),
        ("underline", bool_schema.clone()),
        ("double_underline", bool_schema.clone()),
        ("accounting_underline", bool_schema.clone()),
        ("strikethrough", bool_schema.clone()),
        ("vert_align", json!({"type": "string", "enum": ["normal", "superscript", "subscript"]})),
        ("rotation", json!({"type": "integer", "minimum": -90, "maximum": 90})),
        ("vertical_text", bool_schema.clone()),
        ("halign", json!({"type": "string", "enum": ["general", "left", "center", "right", "center_across", "distributed"]})),
        ("valign", json!({"type": "string", "enum": ["general", "top", "middle", "bottom"]})),
        ("wrap", bool_schema.clone()),
        ("shrink_to_fit", bool_schema.clone()),
        ("indent", json!({"type": "integer", "minimum": 0, "maximum": 15})),
        ("borders", json!({"description": "\"all\" | \"outer\" | \"none\"，或各边对象 {left/right/top/bottom: 线型或 {style, color_hex}}"})),
        ("border_style", json!({"type": "string", "description": "borders 为 all / outer 时的线型"})),
        ("border_color", json!({"type": "string", "description": "边框颜色 #RRGGBB，需同时指定 borders 或单边"})),
        ("border_left", json!({"description": "线型字符串或 {style, color_hex}"})),
        ("border_right", json!({"description": "线型字符串或 {style, color_hex}"})),
        ("border_top", json!({"description": "线型字符串或 {style, color_hex}"})),
        ("border_bottom", json!({"description": "线型字符串或 {style, color_hex}"})),
        ("diagonal", json!({"description": "{up?, down?, style?, color_hex?} 或 null/\"none\" 清除"})),
        ("locked", bool_schema.clone()),
        ("hidden", bool_schema),
    ] {
        props.insert(k.to_owned(), v);
    }
}

fn parse_patch_op(val: &JsonValue) -> Result<PatchOp, String> {
    let obj = expect_object(val)?;
    let tag = req_non_empty_str(obj, "op")?;
    match tag.as_str() {
        "set_cells" => parse_set_cells_op(obj),
        "fill_formula_range" => parse_fill_formula_op(obj),
        "style_range" => parse_style_range_op(obj),
        "manage_sheet" => parse_manage_sheet_op(obj),
        "data_operation" => parse_data_operation_op(obj),
        "comments" | "manage_comments" => parse_comments_op(obj),
        "structure" | "edit_structure" => parse_structure_op(obj),
        "filter" | "set_filter" => parse_filter_op(obj),
        "conditional_format" | "set_conditional_format" => parse_cf_op(obj),
        "validation" | "set_validation" => parse_validation_op(obj),
        "chart" | "manage_chart" => parse_chart_op(obj),
        "pivot" | "manage_pivot" => parse_pivot_op(obj),
        "layout" => parse_layout_op(obj),
        "insert_images" => parse_insert_images_op(obj),
        "hyperlinks" => parse_hyperlinks_op(obj),
        "table" => parse_table_op(obj),
        "shape" => parse_shape_op(obj),
        "sparkline" => parse_sparkline_op(obj),
        "defined_names" => parse_defined_names_op(obj),
        "manage_images" => parse_manage_images_op(obj),
        "sheet_protection" => parse_sheet_protection_op(obj),
        other => Err(format!("未知补丁操作类型：{other}")),
    }
}

fn parse_set_cells_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let raw_edits = obj
        .get("edits")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "缺少必填数组参数 edits".to_owned())?;
    if raw_edits.is_empty() {
        return Err("edits 不能为空".to_owned());
    }
    if raw_edits.len() > super::patch::MAX_PATCH_SET_CELLS_PER_OP {
        return Err(format!(
            "单次 edits 数量需在 1..={} 之间（当前 {} 个）",
            super::patch::MAX_PATCH_SET_CELLS_PER_OP,
            raw_edits.len()
        ));
    }
    let mut edits = Vec::with_capacity(raw_edits.len());
    for (idx, item) in raw_edits.iter().enumerate() {
        let cell_patch =
            parse_cell_patch(item).map_err(|e| format!("edits[{}] 无效：{e}", idx))?;
        edits.push(cell_patch);
    }
    Ok(PatchOp::SetCells { sheet, edits })
}

fn parse_cell_target(
    obj: &serde_json::Map<String, JsonValue>,
) -> Result<(String, (u32, u32)), String> {
    let cell = req_non_empty_str(obj, "cell")?;
    let address = crate::ai_agent::checked_address(&cell)
        .ok_or_else(|| format!("cell 地址无效或超出工作表边界：{cell}"))?;
    let coord = match obj.get("coord") {
        None | Some(JsonValue::Null) => None,
        Some(c) => Some(
            serde_json::from_value::<(u32, u32)>(c.clone())
                .map_err(|e| format!("coord 格式无效：{e}"))?,
        ),
    };

    if coord.is_some_and(|c| c != address) {
        return Err(format!("cell {cell} 与 coord 指定的行列坐标不一致"));
    }
    Ok((cell, address))
}

fn parse_cell_patch(val: &JsonValue) -> Result<CellPatch, String> {
    let obj = expect_object(val)?;
    let (cell, address) = parse_cell_target(obj)?;
    let embed_image_id = opt_non_empty_str(obj, "embed_image_id")?;
    if embed_image_id.is_some() {
        return Err("内嵌图片请使用 insert_images 或 run_python(wb_insert_images)".to_owned());
    }
    let mut value = match obj.get("value") {
        None => None,
        Some(v) => Some(parse_cell_input_value(v)?),
    };
    let formula = opt_non_empty_str(obj, "formula")?;
    if formula.is_some()
        && matches!(
            value,
            Some(CellInputValue::Bool(_) | CellInputValue::Number(_) | CellInputValue::Text(_))
        )
    {
        return Err("同一单元格不能同时指定非空 value 和 formula".to_owned());
    }

    let rich_runs = match obj.get("rich_runs").or_else(|| obj.get("runs")) {
        None | Some(JsonValue::Null) => None,
        Some(v) => {
            if formula.is_some() {
                return Err("同一单元格不能同时指定 rich_runs 和 formula".to_owned());
            }
            let core_runs = crate::ai_agent::style::parse_rich_runs_json(v)?;
            let concat = sheetcore::richtext::runs_text(&core_runs);
            if let Some(ref existing_val) = value {
                match existing_val {
                    CellInputValue::Empty => {}
                    CellInputValue::Text(s) if *s == concat => {}
                    _ => {
                        return Err(
                            "同时指定 value 与 rich_runs 时，value 必须等于 rich_runs 拼接后的文本"
                                .to_owned(),
                        );
                    }
                }
            }
            value = Some(CellInputValue::Text(concat));
            Some(
                core_runs
                    .iter()
                    .map(RichRunPatch::from_core)
                    .collect::<Vec<_>>(),
            )
        }
    };

    let style = parse_style_patch(obj)?;

    Ok(CellPatch {
        cell,
        coord: Some(address),
        value,
        formula,
        rich_runs,
        style,
        embed_image_id: None,
    })
}

fn parse_cell_input_value(v: &JsonValue) -> Result<CellInputValue, String> {
    match v {
        JsonValue::Null => Ok(CellInputValue::Empty),
        JsonValue::Bool(b) => Ok(CellInputValue::Bool(*b)),
        JsonValue::Number(n) if crate::ai_sandbox::io_helpers::integer_loses_precision(n) => {
            Ok(CellInputValue::Text(n.to_string()))
        }
        JsonValue::Number(n) => {
            let f = n
                .as_f64()
                .filter(|x| x.is_finite())
                .ok_or_else(|| "单元格数值超出有效范围".to_owned())?;
            Ok(CellInputValue::Number(f))
        }
        JsonValue::String(s) => Ok(CellInputValue::Text(s.clone())),
        JsonValue::Object(map) if map.contains_key("kind") => {
            if map.get("kind").and_then(JsonValue::as_str) == Some("number")
                && let Some(JsonValue::Number(n)) = map.get("value")
                && crate::ai_sandbox::io_helpers::integer_loses_precision(n)
            {
                return Ok(CellInputValue::Text(n.to_string()));
            }
            serde_json::from_value::<CellInputValue>(v.clone())
                .map_err(|e| format!("单元格值格式无效：{e}"))
        }
        _ => Err("单元格 value 仅支持 null、布尔、数值、字符串或带 kind 的值对象".to_owned()),
    }
}

fn parse_style_patch(obj: &serde_json::Map<String, JsonValue>) -> Result<StylePatch, String> {
    let val = JsonValue::Object(obj.clone());
    let spec = crate::ai_agent::style::AiStyleSpec::parse_fields(&val)?;
    let fill_rgb = if spec.clear_fill {
        Some(None)
    } else {
        spec.fill_rgb.map(Some)
    };
    let fill_pattern = if spec.clear_fill_pattern {
        Some(None)
    } else {
        spec.fill_pattern
            .map(|p| Some(FillPatternPatch { kind: p.kind, fg: p.fg }))
    };
    let halign = spec.halign.map(|h| match h {
        1 => HorizontalAlign::Left,
        2 => HorizontalAlign::Center,
        3 => HorizontalAlign::Right,
        4 => HorizontalAlign::CenterAcross,
        5 => HorizontalAlign::Distributed,
        _ => HorizontalAlign::General,
    });
    let valign = spec.valign.map(|v| match v {
        1 => VerticalAlign::Top,
        2 => VerticalAlign::Middle,
        3 => VerticalAlign::Bottom,
        _ => VerticalAlign::General,
    });
    let borders = spec.borders.map(|b| match b {
        crate::ai_agent::style::AiBorderMode::All => BorderPreset::All,
        crate::ai_agent::style::AiBorderMode::Outer => BorderPreset::Outer,
        crate::ai_agent::style::AiBorderMode::None => BorderPreset::None,
    });
    let map_side = |b: Option<sheetcore::style::Border>| {
        b.map(|bd| BorderSidePatch {
            style: bd.style,
            color: bd.color,
        })
    };
    let diagonal = if spec.clear_diagonal {
        Some(None)
    } else {
        spec.diagonal.map(|d| {
            Some(DiagonalBorderPatch {
                style: d.style,
                color: d.color,
                up: d.up,
                down: d.down,
            })
        })
    };
    Ok(StylePatch {
        font: spec.font,
        size: spec.size,
        bold: spec.bold,
        italic: spec.italic,
        underline: spec.underline,
        double_underline: spec.double_underline,
        accounting_underline: spec.accounting_underline,
        strikethrough: spec.strikethrough,
        vert_align: spec.vert_align,
        rotation: spec.rotation,
        vertical_text: spec.vertical_text,
        fill_rgb,
        fill_pattern,
        font_rgb: spec.font_rgb,
        clear_font_rgb: spec.clear_font_color,
        format: spec.format,
        halign,
        valign,
        wrap: spec.wrap,
        shrink_to_fit: spec.shrink_to_fit,
        indent: spec.indent,
        borders,
        border_style: spec.border_style,
        border_color: spec.border_color,
        border_left: map_side(spec.border_left),
        border_right: map_side(spec.border_right),
        border_top: map_side(spec.border_top),
        border_bottom: map_side(spec.border_bottom),
        diagonal,
        locked: spec.locked,
        hidden: spec.hidden,
    })
}

fn parse_fill_formula_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let range = req_non_empty_str(obj, "range")?;
    let top_left_formula = req_non_empty_str(obj, "top_left_formula")?;
    let format = opt_non_empty_str(obj, "format")?;
    Ok(PatchOp::FillFormulaRange {
        sheet,
        range,
        top_left_formula,
        format,
    })
}

fn parse_style_range_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let range = req_non_empty_str(obj, "range")?;
    let style = parse_style_patch(obj)?;
    if style.is_empty() {
        return Err("style_range 至少需要指定一项样式属性".to_owned());
    }
    Ok(PatchOp::StyleRange {
        sheet,
        range,
        style,
    })
}

fn parse_manage_sheet_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let action_str = opt_non_empty_str(obj, "action")?
        .or(opt_non_empty_str(obj, "op")?)
        .filter(|s| s != "manage_sheet")
        .ok_or_else(|| {
            "缺少工作表操作 action/op（create | switch | rename | delete | duplicate | move | hide | unhide | very_hidden | tab_color）"
                .to_owned()
        })?;
    let action = match action_str.as_str() {
        "create" => SheetOpKind::Create,
        "switch" => SheetOpKind::Switch,
        "rename" => SheetOpKind::Rename,
        "delete" => SheetOpKind::Delete,
        "duplicate" | "copy" => SheetOpKind::Duplicate,
        "move" => SheetOpKind::Move,
        "hide" => SheetOpKind::Hide,
        "unhide" | "show" => SheetOpKind::Unhide,
        "very_hidden" => SheetOpKind::VeryHidden,
        "tab_color" => SheetOpKind::TabColor,
        other => return Err(format!("无效工作表操作：{other}")),
    };
    let name = match (action, obj.get("name")) {
        // 指向已有工作表时按原文传，新名称才去掉首尾空格。
        (SheetOpKind::Create, _) => req_non_empty_str(obj, "name")?,
        (_, Some(JsonValue::String(s))) if !s.is_empty() => s.clone(),
        _ => req_non_empty_str(obj, "name")?,
    };
    let new_name = opt_non_empty_str(obj, "new_name")?;
    if action == SheetOpKind::Rename && new_name.is_none() {
        return Err("重命名工作表时必须提供 new_name".to_owned());
    }
    let to_index = if let Some(idx) = opt_usize(obj, "to_index")? {
        Some(idx)
    } else if let Some(pos) = opt_usize(obj, "position")? {
        Some(pos.saturating_sub(1))
    } else {
        None
    };
    if action == SheetOpKind::Move && to_index.is_none() {
        return Err("移动工作表时必须提供 to_index（0-based）或 position（1-based）".to_owned());
    }
    let tab_color = if let Some(val) = obj.get("tab_color").or_else(|| obj.get("color_hex")) {
        Some(parse_optional_rgb_clearable(val, "tab_color")?)
    } else {
        None
    };
    if action == SheetOpKind::TabColor && tab_color.is_none() {
        return Err("设置标签色时必须提供 tab_color（#RRGGBB 或 null）".to_owned());
    }
    Ok(PatchOp::ManageSheet {
        action,
        name,
        new_name,
        to_index,
        tab_color,
    })
}

fn parse_data_operation_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let range = opt_non_empty_str(obj, "range")?.unwrap_or_default();
    let key_column = opt_non_empty_str(obj, "key_column")?;
    let op_field = opt_non_empty_str(obj, "op")?.filter(|s| s != "data_operation");
    let used_op_field = op_field.is_some();
    let action_str = op_field
        .or(opt_non_empty_str(obj, "action")?)
        .ok_or_else(|| "缺少数据操作 action/op".to_owned())?;
    let action = match action_str.as_str() {
        "sort_asc" => DataOpKind::SortAsc,
        "sort_desc" => DataOpKind::SortDesc,
        "multi_sort" => DataOpKind::MultiSort,
        "highlight_duplicates" => DataOpKind::HighlightDuplicates,
        "deduplicate" => DataOpKind::Deduplicate,
        "merge_same" => DataOpKind::MergeSame,
        "merge_cells" | "merge" => DataOpKind::MergeCells,
        "merge_across" => DataOpKind::MergeAcross,
        "merge_contents" => DataOpKind::MergeContents,
        "unmerge_cells" | "unmerge" => DataOpKind::UnmergeCells,
        "unmerge_and_fill" => DataOpKind::UnmergeAndFill,
        "clear_contents" => DataOpKind::ClearContents,
        "clear_formats" => DataOpKind::ClearFormats,
        "clear_all" => DataOpKind::ClearAll,
        "text_to_columns" => DataOpKind::TextToColumns,
        "flash_fill" => DataOpKind::FlashFill,
        "find_replace" => DataOpKind::FindReplace,
        "fill_blanks" => DataOpKind::FillBlanks,
        "subtotal" => DataOpKind::Subtotal,
        other => return Err(format!("无效数据操作：{other}")),
    };
    let mut opt_map = serde_json::Map::new();
    if let Some(JsonValue::Object(nested)) = obj.get("options") {
        for (k, v) in nested {
            opt_map.insert(k.clone(), v.clone());
        }
    }
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "op" | "sheet" | "range" | "key_column" | "options" | "expected_revision"
        ) {
            continue;
        }
        // Preserve nested sub-action (e.g. `data_operation(op="subtotal", action="remove")`)
        // when `op` already supplied the outer DataOpKind.
        if k == "action" && !used_op_field {
            continue;
        }
        opt_map.insert(k.clone(), v.clone());
    }
    let options = (!opt_map.is_empty()).then_some(JsonValue::Object(opt_map));
    Ok(PatchOp::DataOperation {
        sheet,
        range,
        action,
        key_column,
        options,
    })
}

fn parse_comments_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let arr = obj
        .get("ops")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "缺少批注操作数组 ops".to_owned())?;
    if arr.is_empty() {
        return Err("批注操作 ops 不能为空".to_owned());
    }
    let mut ops = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let m = expect_object(item).map_err(|e| format!("ops[{idx}]：{e}"))?;
        let action_str = req_non_empty_str(m, "action")?;
        let action = match action_str.as_str() {
            "set" => CommentActionKind::Set,
            "reply" => CommentActionKind::Reply,
            "edit_reply" => CommentActionKind::EditReply,
            "delete_reply" => CommentActionKind::DeleteReply,
            "resolve" => CommentActionKind::Resolve,
            "reopen" => CommentActionKind::Reopen,
            "delete" => CommentActionKind::Delete,
            "pin" => CommentActionKind::Pin,
            "unpin" => CommentActionKind::Unpin,
            other => return Err(format!("ops[{idx}] 无效批注操作：{other}")),
        };
        let (cell, _) = parse_cell_target(m)?;
        let text = opt_non_empty_str(m, "text")?;
        if matches!(
            action,
            CommentActionKind::Set | CommentActionKind::Reply | CommentActionKind::EditReply
        ) && text.is_none()
        {
            return Err(format!("ops[{idx}] 新建、回复或编辑回复时必须提供 text"));
        }
        let reply_index = opt_usize(m, "reply_index")?;
        if matches!(
            action,
            CommentActionKind::EditReply | CommentActionKind::DeleteReply
        ) && reply_index.is_none()
        {
            return Err(format!("ops[{idx}] 编辑或删除单条回复时必须提供 0-based reply_index"));
        }
        let author = opt_non_empty_str(m, "author")?;
        let threaded = opt_bool(m, "threaded")?.unwrap_or(false);
        ops.push(CommentPatchOp {
            action,
            cell,
            text,
            author,
            threaded,
            reply_index,
        });
    }
    Ok(PatchOp::Comments { sheet, ops })
}

fn parse_structure_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?.unwrap_or_default();
    let range = req_non_empty_str(obj, "range")?;
    let action_str = opt_non_empty_str(obj, "action")?
        .or(opt_non_empty_str(obj, "operation")?)
        .ok_or_else(|| "缺少结构操作 action/operation".to_owned())?;
    let action = match action_str.as_str() {
        "insert_rows" => StructureOpKind::InsertRows,
        "delete_rows" => StructureOpKind::DeleteRows,
        "insert_columns" => StructureOpKind::InsertColumns,
        "delete_columns" => StructureOpKind::DeleteColumns,
        "group_rows" => StructureOpKind::GroupRows,
        "ungroup_rows" => StructureOpKind::UngroupRows,
        "group_columns" => StructureOpKind::GroupColumns,
        "ungroup_columns" => StructureOpKind::UngroupColumns,
        "shift_cells_right" => StructureOpKind::ShiftCellsRight,
        "shift_cells_down" => StructureOpKind::ShiftCellsDown,
        "shift_cells_left" => StructureOpKind::ShiftCellsLeft,
        "shift_cells_up" => StructureOpKind::ShiftCellsUp,
        other => return Err(format!("无效结构操作：{other}")),
    };
    Ok(PatchOp::Structure {
        sheet,
        range,
        action,
    })
}

fn parse_filter_cmp_op(raw: &str) -> Result<FilterCompareOp, String> {
    match raw {
        "equal" | "eq" => Ok(FilterCompareOp::Equal),
        "not_equal" | "ne" => Ok(FilterCompareOp::NotEqual),
        "greater" | "gt" => Ok(FilterCompareOp::Greater),
        "greater_equal" | "ge" => Ok(FilterCompareOp::GreaterEqual),
        "less" | "lt" => Ok(FilterCompareOp::Less),
        "less_equal" | "le" => Ok(FilterCompareOp::LessEqual),
        "contains" => Ok(FilterCompareOp::Contains),
        "not_contains" => Ok(FilterCompareOp::NotContains),
        "begins" | "begins_with" => Ok(FilterCompareOp::Begins),
        "ends" | "ends_with" => Ok(FilterCompareOp::Ends),
        "between" => Ok(FilterCompareOp::Between),
        other => Err(format!("无效筛选比较运算符：{other}")),
    }
}

fn parse_filter_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let nested = nested_spec(obj, "filter")?;
    let spec_obj = nested.as_ref().unwrap_or(obj);
    let sheet = opt_sheet_name(spec_obj)?.unwrap_or_default();
    let range = req_non_empty_str(spec_obj, "range")?;
    let operation = req_non_empty_str(spec_obj, "operation")?;
    let spec = match operation.as_str() {
        "enable" => FilterOpSpec::Enable,
        "values" => {
            let column = req_non_empty_str(spec_obj, "column")?;
            let values = req_string_array(spec_obj, "values")?;
            FilterOpSpec::Values { column, values }
        }
        "compare" => {
            let column = req_non_empty_str(spec_obj, "column")?;
            let operator = parse_filter_cmp_op(&req_non_empty_str(spec_obj, "operator")?)?;
            let value = req_str_allow_empty(spec_obj, "value")?;
            let second = opt_non_empty_str(spec_obj, "second")?;
            if operator == FilterCompareOp::Between && second.is_none() {
                return Err("between 筛选必须提供 second".to_owned());
            }
            let operator2 = opt_non_empty_str(spec_obj, "operator2")?
                .map(|s| parse_filter_cmp_op(&s))
                .transpose()?;
            let value2 = match spec_obj.get("value2") {
                None | Some(JsonValue::Null) => None,
                Some(JsonValue::String(s)) => Some(s.clone()),
                Some(JsonValue::Number(n)) => Some(n.to_string()),
                Some(_) => return Err("参数 value2 必须是字符串或数字".to_owned()),
            };
            let and_op = opt_bool(spec_obj, "and_op")?;
            FilterOpSpec::Compare {
                column,
                operator,
                value,
                second,
                operator2,
                value2,
                and_op,
            }
        }
        "color" => {
            let column = req_non_empty_str(spec_obj, "column")?;
            let fill_rgb = if let Some(v) = spec_obj.get("fill_hex").or_else(|| spec_obj.get("fill_rgb")) {
                Some(parse_optional_rgb_clearable(v, "fill_hex")?)
            } else {
                None
            };
            let font_rgb = opt_rgb_field(spec_obj, "font_hex")?
                .or(opt_rgb_field(spec_obj, "font_rgb")?);
            if fill_rgb.is_none() && font_rgb.is_none() {
                return Err("color 筛选需要提供 fill_hex 或 font_hex".to_owned());
            }
            FilterOpSpec::Color {
                column,
                fill_rgb,
                font_rgb,
            }
        }
        "top" => {
            let column = req_non_empty_str(spec_obj, "column")?;
            let top = opt_bool(spec_obj, "top")?.unwrap_or(true);
            let count = opt_usize(spec_obj, "count")?.unwrap_or(10);
            if count == 0 {
                return Err("top 筛选的 count 必须大于 0".to_owned());
            }
            let percent = opt_bool(spec_obj, "percent")?.unwrap_or(false);
            FilterOpSpec::Top {
                column,
                top,
                count,
                percent,
            }
        }
        "dynamic" => {
            let column = req_non_empty_str(spec_obj, "column")?;
            let dynamic = opt_non_empty_str(spec_obj, "dynamic")?
                .or(opt_non_empty_str(spec_obj, "filter")?)
                .or(opt_non_empty_str(spec_obj, "period")?)
                .or(opt_non_empty_str(spec_obj, "operator")?)
                .ok_or_else(|| "dynamic 筛选缺少 dynamic 类型参数".to_owned())?;
            FilterOpSpec::Dynamic { column, dynamic }
        }
        "clear_column" => FilterOpSpec::ClearColumn {
            column: req_non_empty_str(spec_obj, "column")?,
        },
        "remove" => FilterOpSpec::Remove,
        other => return Err(format!("无效筛选操作：{other}")),
    };
    Ok(PatchOp::Filter { sheet, range, spec })
}

fn parse_cf_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let nested = nested_spec(obj, "conditional_format")?;
    let spec_obj = nested.as_ref().unwrap_or(obj);
    let sheet = opt_sheet_name(spec_obj)?.unwrap_or_default();
    let range = req_non_empty_str(spec_obj, "range")?;
    let operation = req_non_empty_str(spec_obj, "operation")?;
    let has_extended = spec_obj.keys().any(|k| {
        !matches!(
            k.as_str(),
            "op" | "sheet" | "range" | "operation" | "low_color" | "mid_color" | "high_color" | "expected_revision"
        )
    });
    let spec = match operation.as_str() {
        "color_scale" if !has_extended => ConditionalFormatSpec::ColorScale {
            low_color: opt_rgb_field(spec_obj, "low_color")?,
            mid_color: opt_rgb_field(spec_obj, "mid_color")?,
            high_color: opt_rgb_field(spec_obj, "high_color")?,
        },
        "data_bar" if !has_extended => ConditionalFormatSpec::DataBar {
            high_color: opt_rgb_field(spec_obj, "high_color")?,
        },
        "clear" => ConditionalFormatSpec::Clear,
        "clear_sheet" => ConditionalFormatSpec::ClearSheet,
        "color_scale"
        | "data_bar"
        | "icon_set"
        | "cell_is"
        | "text_match"
        | "time_period"
        | "blanks"
        | "not_blanks"
        | "errors"
        | "not_errors"
        | "duplicate"
        | "unique"
        | "top"
        | "bottom"
        | "above_average"
        | "below_average"
        | "formula" => ConditionalFormatSpec::Rule(JsonValue::Object(spec_obj.clone())),
        other => return Err(format!("无效条件格式操作：{other}")),
    };
    Ok(PatchOp::ConditionalFormat { sheet, range, spec })
}

fn parse_validation_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let nested = nested_spec(obj, "validation")?;
    let spec_obj = nested.as_ref().unwrap_or(obj);
    let sheet = opt_sheet_name(spec_obj)?.unwrap_or_default();
    let range = req_non_empty_str(spec_obj, "range")?;
    let kind = req_non_empty_str(spec_obj, "kind")?;
    if !matches!(
        kind.as_str(),
        "list"
            | "whole"
            | "decimal"
            | "date"
            | "time"
            | "textLength"
            | "text_length"
            | "custom"
            | "any"
            | "none"
            | "cascade"
            | "clear"
    ) {
        return Err(format!("无效数据验证类型 kind：{kind}"));
    }
    let items = match spec_obj.get("items") {
        None | Some(JsonValue::Null) => None,
        Some(_) => Some(req_string_array(spec_obj, "items")?),
    };
    let mut extra_map = serde_json::Map::new();
    for (k, v) in spec_obj {
        if !matches!(
            k.as_str(),
            "op" | "sheet"
                | "range"
                | "kind"
                | "operator"
                | "formula1"
                | "formula2"
                | "items"
                | "allow_blank"
                | "multi_select"
                | "expected_revision"
        ) {
            extra_map.insert(k.clone(), v.clone());
        }
    }
    let extra = (!extra_map.is_empty()).then_some(JsonValue::Object(extra_map));
    let spec = ValidationSpec {
        kind,
        operator: opt_non_empty_str(spec_obj, "operator")?,
        formula1: opt_non_empty_str(spec_obj, "formula1")?,
        formula2: opt_non_empty_str(spec_obj, "formula2")?,
        items,
        allow_blank: opt_bool(spec_obj, "allow_blank")?,
        multi_select: opt_bool(spec_obj, "multi_select")?,
        extra,
    };
    Ok(PatchOp::Validation { sheet, range, spec })
}

fn is_supported_chart_kind(k: &str) -> bool {
    matches!(
        k,
        "column"
            | "column_stacked"
            | "columnStacked"
            | "column_stacked_100"
            | "columnStacked100"
            | "bar"
            | "bar_stacked"
            | "barStacked"
            | "bar_stacked_100"
            | "barStacked100"
            | "line"
            | "line_stacked"
            | "lineStacked"
            | "area"
            | "area_stacked"
            | "areaStacked"
            | "area_stacked_100"
            | "areaStacked100"
            | "pie"
            | "doughnut"
            | "scatter"
            | "bubble"
            | "radar"
            | "combo"
            | "waterfall"
            | "funnel"
            | "treemap"
            | "histogram"
            | "box_whisker"
            | "boxWhisker"
    )
}

fn extract_chart_options(spec_obj: &serde_json::Map<String, JsonValue>) -> Option<JsonValue> {
    let mut m = serde_json::Map::new();
    for (k, v) in spec_obj {
        if !matches!(
            k.as_str(),
            "op" | "sheet" | "range" | "operation" | "kind" | "title" | "target" | "expected_revision"
        ) {
            m.insert(k.clone(), v.clone());
        }
    }
    (!m.is_empty()).then_some(JsonValue::Object(m))
}

fn parse_chart_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let nested = nested_spec(obj, "chart")?;
    let spec_obj = nested.as_ref().unwrap_or(obj);
    let sheet = opt_sheet_name(spec_obj)?.unwrap_or_default();
    let range = req_non_empty_str(spec_obj, "range")?;
    let operation = req_non_empty_str(spec_obj, "operation")?;
    let spec = match operation.as_str() {
        "create" => {
            let kind = opt_non_empty_str(spec_obj, "kind")?.unwrap_or_else(|| "column".to_owned());
            if !is_supported_chart_kind(&kind) {
                return Err(format!("无效图表类型 kind：{kind}"));
            }
            ChartOpSpec::Create {
                kind,
                title: opt_non_empty_str(spec_obj, "title")?,
                options: extract_chart_options(spec_obj),
            }
        }
        "update" => {
            let target = req_non_empty_str(spec_obj, "target")?;
            let kind = opt_non_empty_str(spec_obj, "kind")?;
            if let Some(ref k) = kind
                && !is_supported_chart_kind(k)
            {
                return Err(format!("无效图表类型 kind：{k}"));
            }
            ChartOpSpec::Update {
                target,
                kind,
                title: opt_non_empty_str(spec_obj, "title")?,
                options: extract_chart_options(spec_obj),
            }
        }
        "delete" => ChartOpSpec::Delete {
            target: req_non_empty_str(spec_obj, "target")?,
        },
        other => return Err(format!("无效图表操作：{other}")),
    };
    Ok(PatchOp::Chart { sheet, range, spec })
}

fn parse_pivot_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let nested = nested_spec(obj, "pivot")?;
    let spec_obj = nested.as_ref().unwrap_or(obj);
    let sheet = opt_sheet_name(spec_obj)?.unwrap_or_default();
    let range = req_non_empty_str(spec_obj, "range")?;
    let operation = req_non_empty_str(spec_obj, "operation")?;
    let spec = match operation.as_str() {
        "create" => {
            let is_rich = spec_obj.contains_key("row_columns")
                || spec_obj.contains_key("col_columns")
                || spec_obj.contains_key("filter_columns")
                || spec_obj.contains_key("values")
                || spec_obj.contains_key("destination_sheet")
                || spec_obj.contains_key("new_sheet")
                || spec_obj.contains_key("name")
                || spec_obj.contains_key("layout")
                || spec_obj.contains_key("subtotals")
                || spec_obj.contains_key("row_grand_totals")
                || spec_obj.contains_key("col_grand_totals")
                || spec_obj.contains_key("style_name")
                || spec_obj.contains_key("banded_rows")
                || spec_obj.contains_key("banded_cols")
                || spec_obj.contains_key("repeat_labels");
            if is_rich {
                PivotOpSpec::CreateRich(JsonValue::Object(spec_obj.clone()))
            } else {
                let group_column = opt_usize(spec_obj, "group_column")?
                    .filter(|&v| v >= 1)
                    .ok_or_else(|| "创建透视表必须提供从 1 开始的 group_column 或 row_columns".to_owned())?;
                let value_column = opt_usize(spec_obj, "value_column")?
                    .filter(|&v| v >= 1)
                    .ok_or_else(|| "创建透视表必须提供从 1 开始的 value_column 或 values".to_owned())?;
                let destination = req_non_empty_str(spec_obj, "destination")?;
                let aggregation = opt_non_empty_str(spec_obj, "aggregation")?;
                if let Some(ref agg) = aggregation
                    && !matches!(
                        agg.as_str(),
                        "sum"
                            | "count"
                            | "average"
                            | "min"
                            | "max"
                            | "product"
                            | "count_numbers"
                            | "stddev"
                            | "stddevp"
                            | "var"
                            | "varp"
                    )
                {
                    return Err(format!("无效透视表聚合方式：{agg}"));
                }
                PivotOpSpec::Create {
                    group_column,
                    value_column,
                    aggregation,
                    destination,
                }
            }
        }
        "update" => PivotOpSpec::Update(JsonValue::Object(spec_obj.clone())),
        "add_slicer" => PivotOpSpec::AddSlicer(JsonValue::Object(spec_obj.clone())),
        "refresh" => PivotOpSpec::Refresh,
        "delete" => PivotOpSpec::Delete,
        other => return Err(format!("无效透视表操作：{other}")),
    };
    Ok(PatchOp::Pivot { sheet, range, spec })
}

fn parse_axis_indices(
    val: Option<&JsonValue>,
    is_col: bool,
    field: &str,
) -> Result<Vec<u32>, String> {
    let Some(val) = val else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val.as_array().ok_or_else(|| format!("{field} 必须是数组"))?;
    let limit = if is_col {
        crate::ai_sandbox::host_ops::MAX_COL_1BASED
    } else {
        crate::ai_sandbox::host_ops::MAX_ROW_1BASED
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        if let Some(n) = item.as_i64() {
            if !(0..limit).contains(&n) {
                return Err(format!("{field}[{i}] 索引超出范围"));
            }
            out.push(n as u32);
        } else if is_col
            && let Some(s) = item.as_str()
            && let Some((_, c)) = crate::ai_agent::checked_address(&format!("{}1", s.trim()))
        {
            out.push(c);
        } else {
            return Err(format!("{field}[{i}] 索引无效"));
        }
    }
    Ok(out)
}

fn parse_layout_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let row_heights = parse_axis_sizes(obj.get("row_heights"), "row", "row_heights")?;
    let col_widths = parse_axis_sizes(obj.get("col_widths"), "col", "col_widths")?;
    let autofit_cols = parse_axis_indices(obj.get("autofit_cols"), true, "autofit_cols")?;
    let autofit_rows = parse_axis_indices(obj.get("autofit_rows"), false, "autofit_rows")?;
    let hide_rows = parse_axis_indices(obj.get("hide_rows"), false, "hide_rows")?;
    let unhide_rows = parse_axis_indices(obj.get("unhide_rows"), false, "unhide_rows")?;
    let hide_cols = parse_axis_indices(obj.get("hide_cols"), true, "hide_cols")?;
    let unhide_cols = parse_axis_indices(obj.get("unhide_cols"), true, "unhide_cols")?;
    let freeze = match obj.get("freeze") {
        None => None,
        Some(JsonValue::Null) => Some(None),
        Some(JsonValue::String(s)) if s.trim().is_empty() || s.eq_ignore_ascii_case("none") => {
            Some(None)
        }
        Some(JsonValue::String(s)) => {
            let (r, c) = crate::ai_agent::checked_address(s.trim())
                .ok_or_else(|| format!("freeze 单元格地址无效：{s}"))?;
            Some(Some((r, c)))
        }
        Some(JsonValue::Array(pair)) if pair.len() == 2 => {
            let r = pair[0]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| i64::from(v) < crate::ai_sandbox::host_ops::MAX_ROW_1BASED)
                .ok_or_else(|| "freeze 行索引无效".to_owned())?;
            let c = pair[1]
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&v| i64::from(v) < crate::ai_sandbox::host_ops::MAX_COL_1BASED)
                .ok_or_else(|| "freeze 列索引无效".to_owned())?;
            Some(Some((r, c)))
        }
        Some(_) => return Err("freeze 需为 A1 单元格地址、[row, col] 或 null".to_owned()),
    };
    if let Some(Some((rows, cols))) = freeze {
        use crate::structural_ops::{MAX_FREEZE_COLS, MAX_FREEZE_ROWS};
        if rows > MAX_FREEZE_ROWS || cols > MAX_FREEZE_COLS {
            return Err(format!(
                "最多冻结前 {MAX_FREEZE_ROWS} 行、{MAX_FREEZE_COLS} 列，请求为 {rows} 行、{cols} 列"
            ));
        }
    }
    let view = match obj.get("view") {
        None | Some(JsonValue::Null) => None,
        Some(v) if v.is_object() => Some(v.clone()),
        Some(_) => return Err("view 必须是 JSON 对象".to_owned()),
    };
    let page_setup = match obj.get("page_setup") {
        None | Some(JsonValue::Null) => None,
        Some(v) if v.is_object() => Some(v.clone()),
        Some(_) => return Err("page_setup 必须是 JSON 对象".to_owned()),
    };
    if row_heights.is_empty()
        && col_widths.is_empty()
        && autofit_cols.is_empty()
        && autofit_rows.is_empty()
        && hide_rows.is_empty()
        && unhide_rows.is_empty()
        && hide_cols.is_empty()
        && unhide_cols.is_empty()
        && freeze.is_none()
        && view.is_none()
        && page_setup.is_none()
    {
        return Err(
            "layout 至少需要提供 row_heights、col_widths、autofit_*、hide/unhide_*、freeze、view 或 page_setup"
                .to_owned(),
        );
    }
    Ok(PatchOp::Layout {
        sheet,
        row_heights,
        col_widths,
        autofit_cols,
        autofit_rows,
        hide_rows,
        unhide_rows,
        hide_cols,
        unhide_cols,
        freeze,
        view,
        page_setup,
    })
}

fn parse_axis_sizes(
    val: Option<&JsonValue>,
    index_key: &str,
    field: &str,
) -> Result<Vec<(u32, f32)>, String> {
    let Some(val) = val else {
        return Ok(Vec::new());
    };
    if val.is_null() {
        return Ok(Vec::new());
    }
    let arr = val
        .as_array()
        .ok_or_else(|| format!("{field} 必须是数组"))?;
    let limit = if index_key == "row" {
        crate::ai_sandbox::host_ops::MAX_ROW_1BASED
    } else {
        crate::ai_sandbox::host_ops::MAX_COL_1BASED
    };
    let mut out = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let (idx, px) = match item {
            JsonValue::Array(pair) if pair.len() == 2 => (pair[0].as_i64(), pair[1].as_f64()),
            JsonValue::Object(map) => (
                map.get(index_key).and_then(JsonValue::as_i64),
                map.get("px").and_then(JsonValue::as_f64),
            ),
            _ => return Err(format!("{field}[{i}] 需要 [index, px] 或对象格式")),
        };
        let idx = idx.filter(|n| (0..limit).contains(n))
            .ok_or_else(|| format!("{field}[{i}] 索引无效或超出工作表边界"))?;
        let px = px.filter(|v| (1.0..=2000.0).contains(v))
            .ok_or_else(|| format!("{field}[{i}] 像素尺寸必须在 1 到 2000 之间"))?;
        out.push((idx as u32, px as f32));
    }
    Ok(out)
}

fn parse_insert_images_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let arr = obj
        .get("items")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "insert_images 缺少 items 数组".to_owned())?;
    if arr.is_empty() {
        return Err("insert_images.items 不能为空".to_owned());
    }
    let mut items = Vec::with_capacity(arr.len());
    for (i, item) in arr.iter().enumerate() {
        let m = expect_object(item).map_err(|e| format!("items[{i}]：{e}"))?;
        let (cell, _) = parse_cell_target(m)?;
        let virtual_path = opt_non_empty_str(m, "virtual_path")?
            .or(opt_non_empty_str(m, "path")?)
            .ok_or_else(|| format!("items[{i}] 缺少 virtual_path"))?;
        let fit = match opt_non_empty_str(m, "fit")?.as_deref() {
            None | Some("contain") => ImageFitMode::Contain,
            Some("embed") => ImageFitMode::Embed,
            Some("stretch") => ImageFitMode::Stretch,
            Some(other) => return Err(format!("items[{i}] 无效插图模式 fit：{other}")),
        };
        let max_dim_px = match m.get("max_dim_px") {
            None | Some(JsonValue::Null) => None,
            Some(v) => Some(
                v.as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| (16..=4096).contains(&n))
                    .ok_or_else(|| format!("items[{i}] max_dim_px 必须在 16..=4096 之间"))?,
            ),
        };
        items.push(ImageInsertSpec {
            cell,
            virtual_path,
            fit,
            max_dim_px,
        });
    }
    Ok(PatchOp::InsertImages { sheet, items })
}

fn parse_hyperlinks_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let sheet = opt_sheet_name(obj)?;
    let arr = obj
        .get("ops")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "hyperlinks 缺少 ops 数组".to_owned())?;
    if arr.is_empty() || arr.len() > 500 {
        return Err("hyperlinks.ops 数量需在 1..=500 之间".to_owned());
    }
    Ok(PatchOp::Hyperlinks {
        sheet,
        ops: arr.clone(),
    })
}

fn strip_outer_patch_op(obj: &serde_json::Map<String, JsonValue>) -> JsonValue {
    let mut map = obj.clone();
    map.remove("op");
    map.remove("spec");
    JsonValue::Object(map)
}

/// An op may write its arguments beside `op` or inside `spec`. Returns them as one
/// object when `spec` is used, so that a sheet or action given in the other place is
/// not lost. Two different values for one argument are refused.
fn nested_spec(
    obj: &serde_json::Map<String, JsonValue>,
    tool: &str,
) -> Result<Option<serde_json::Map<String, JsonValue>>, String> {
    let mut spec = match obj.get("spec") {
        None | Some(JsonValue::Null) => return Ok(None),
        Some(JsonValue::Object(spec)) => spec.clone(),
        Some(_) => return Err(format!("{tool}.spec 必须是对象")),
    };
    for (key, value) in obj {
        if matches!(key.as_str(), "op" | "spec") || value.is_null() {
            continue;
        }
        match spec.get(key) {
            None | Some(JsonValue::Null) => {
                spec.insert(key.clone(), value.clone());
            }
            Some(inner) if inner == value => {}
            Some(_) => return Err(format!("{tool} 的 {key} 在 spec 内外取值不同，请只保留一个")),
        }
    }
    Ok(Some(spec))
}

/// The same for the object tools, which take all their arguments as one value.
fn object_spec(
    obj: &serde_json::Map<String, JsonValue>,
    tool: &str,
) -> Result<(Option<String>, JsonValue), String> {
    let spec = match nested_spec(obj, tool)? {
        Some(spec) => JsonValue::Object(spec),
        None => strip_outer_patch_op(obj),
    };
    Ok((opt_sheet_name(expect_object(&spec)?)?, spec))
}

fn parse_table_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let (sheet, spec) = object_spec(obj, "table")?;
    let range = opt_non_empty_str(expect_object(&spec)?, "range")?.unwrap_or_default();
    Ok(PatchOp::Table { sheet, range, spec })
}

fn parse_shape_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let (sheet, spec) = object_spec(obj, "shape")?;
    Ok(PatchOp::Shape { sheet, spec })
}

fn parse_sparkline_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let (sheet, spec) = object_spec(obj, "sparkline")?;
    Ok(PatchOp::Sparkline { sheet, spec })
}

fn parse_defined_names_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let ops = if let Some(arr) = obj.get("ops").and_then(JsonValue::as_array) {
        if arr.is_empty() || arr.len() > 200 {
            return Err("defined_names.ops 数量需在 1..=200 之间".to_owned());
        }
        arr.clone()
    } else if obj.contains_key("action") || obj.contains_key("name") {
        vec![strip_outer_patch_op(obj)]
    } else {
        return Err("defined_names 缺少 ops 数组或 action/name".to_owned());
    };
    Ok(PatchOp::DefinedNames { ops })
}

fn parse_manage_images_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let (sheet, spec) = object_spec(obj, "manage_images")?;
    Ok(PatchOp::ManageImages { sheet, spec })
}

fn parse_sheet_protection_op(obj: &serde_json::Map<String, JsonValue>) -> Result<PatchOp, String> {
    let (sheet, spec) = object_spec(obj, "sheet_protection")?;
    Ok(PatchOp::SheetProtection { sheet, spec })
}

fn parse_slice_spec(val: &JsonValue) -> Result<SliceSpec, String> {
    let obj = expect_object(val)?;
    let total = opt_usize(obj, "total")?
        .filter(|&n| (1..=1_000_000).contains(&n))
        .ok_or_else(|| "slice.total 必须在 1..=1_000_000 范围内".to_owned())?;
    let batch_size = opt_usize(obj, "batch_size")?
        .filter(|&n| (1..=10_000).contains(&n))
        .ok_or_else(|| "slice.batch_size 必须在 1..=10_000 范围内".to_owned())?;
    let mode = match opt_non_empty_str(obj, "mode")?.as_deref() {
        None | Some("workbook") => SliceMode::Workbook,
        Some("export") => SliceMode::Export,
        Some(other) => return Err(format!("slice.mode 仅支持 workbook 或 export，收到：{other}")),
    };
    let unit = opt_non_empty_str(obj, "unit")?;
    let bytes_per_item = opt_usize(obj, "bytes_per_item")?.unwrap_or(0);
    Ok(SliceSpec {
        total,
        batch_size,
        mode,
        unit,
        bytes_per_item,
    })
}

// ============================================================================
// Small JSON Validation Primitives
// ============================================================================

fn expect_object(val: &JsonValue) -> Result<&serde_json::Map<String, JsonValue>, String> {
    val.as_object()
        .ok_or_else(|| "工具参数必须是 JSON 对象".to_owned())
}

fn expect_object_or_null(val: &JsonValue) -> Result<&serde_json::Map<String, JsonValue>, String> {
    static EMPTY: std::sync::OnceLock<serde_json::Map<String, JsonValue>> =
        std::sync::OnceLock::new();
    match val {
        JsonValue::Object(map) => Ok(map),
        JsonValue::Null => Ok(EMPTY.get_or_init(serde_json::Map::new)),
        _ => Err("工具参数必须是 JSON 对象".to_owned()),
    }
}

fn req_non_empty_str(
    obj: &serde_json::Map<String, JsonValue>,
    key: &str,
) -> Result<String, String> {
    opt_non_empty_str(obj, key)?.ok_or_else(|| format!("缺少必填非空字符串参数 {key}"))
}

fn req_str_allow_empty(
    obj: &serde_json::Map<String, JsonValue>,
    key: &str,
) -> Result<String, String> {
    obj.get(key)
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
        .ok_or_else(|| format!("缺少必填字符串参数 {key}"))
}

/// 工作表名保留首尾空格，那是名称的一部分。
fn opt_sheet_name(obj: &serde_json::Map<String, JsonValue>) -> Result<Option<String>, String> {
    match obj.get("sheet") {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => Ok(sheet_ref::given(Some(s)).map(str::to_owned)),
        Some(_) => Err("参数 sheet 必须是字符串".to_owned()),
    }
}

fn opt_non_empty_str(
    obj: &serde_json::Map<String, JsonValue>,
    key: &str,
) -> Result<Option<String>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(format!("参数 {key} 必须是字符串")),
    }
}

fn opt_bool(obj: &serde_json::Map<String, JsonValue>, key: &str) -> Result<Option<bool>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(JsonValue::Bool(b)) => Ok(Some(*b)),
        Some(_) => Err(format!("参数 {key} 必须是布尔值")),
    }
}

fn opt_usize(
    obj: &serde_json::Map<String, JsonValue>,
    key: &str,
) -> Result<Option<usize>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some)
            .ok_or_else(|| format!("参数 {key} 必须是非负整数")),
    }
}

fn opt_u64(obj: &serde_json::Map<String, JsonValue>, key: &str) -> Result<Option<u64>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(v) => v
            .as_u64()
            .map(Some)
            .ok_or_else(|| format!("参数 {key} 必须是非负整数")),
    }
}

fn req_string_array(
    obj: &serde_json::Map<String, JsonValue>,
    key: &str,
) -> Result<Vec<String>, String> {
    let arr = obj
        .get(key)
        .and_then(JsonValue::as_array)
        .ok_or_else(|| format!("参数 {key} 必须是字符串数组"))?;
    arr.iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("参数 {key} 数组元素必须为字符串"))
        })
        .collect()
}

fn opt_rgb_field(
    obj: &serde_json::Map<String, JsonValue>,
    key: &str,
) -> Result<Option<[u8; 3]>, String> {
    match obj.get(key) {
        None | Some(JsonValue::Null) => Ok(None),
        Some(val) => parse_rgb_value(val, key).map(Some),
    }
}

fn parse_optional_rgb_clearable(val: &JsonValue, key: &str) -> Result<Option<[u8; 3]>, String> {
    match val {
        JsonValue::Null => Ok(None),
        JsonValue::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
                Ok(None)
            } else {
                parse_hex_rgb(trimmed, key).map(Some)
            }
        }
        other => parse_rgb_value(other, key).map(Some),
    }
}

fn parse_rgb_value(val: &JsonValue, key: &str) -> Result<[u8; 3], String> {
    match val {
        JsonValue::String(s) => parse_hex_rgb(s.trim(), key),
        JsonValue::Array(arr) if arr.len() == 3 => {
            let mut rgb = [0u8; 3];
            for (i, elem) in arr.iter().enumerate() {
                let byte = elem
                    .as_u64()
                    .and_then(|v| u8::try_from(v).ok())
                    .ok_or_else(|| format!("{key} RGB 分量必须在 0..=255"))?;
                rgb[i] = byte;
            }
            Ok(rgb)
        }
        _ => Err(format!("{key} 应为 #RRGGBB 字符串或 [r, g, b] 数组")),
    }
}

fn parse_hex_rgb(raw: &str, key: &str) -> Result<[u8; 3], String> {
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if hex.len() != 6 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("{key} 应为 #RRGGBB 颜色值"));
    }
    let packed = u32::from_str_radix(hex, 16).map_err(|_| format!("{key} 颜色值无效"))?;
    Ok([
        ((packed >> 16) & 0xFF) as u8,
        ((packed >> 8) & 0xFF) as u8,
        (packed & 0xFF) as u8,
    ])
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::ai_runtime::orchestrator::{ApprovalPrompter, ToolOrchestrator};
    use crate::ai_runtime::patch::{PatchCommitStats, PendingRoomTxKind, SheetPatchPreview};
    use crate::ai_runtime::protocol::{
        ApprovalDecision, ApprovalId, ApprovalRequest, ExportedFileRecord,
    };
    use crate::ai_runtime::traits::{
        CodeExecOutcome, CodeExecutionBackend, McpCallResult, SandboxProgressEvent,
        SandboxSnapshot, StagedSandboxPatchBox, StaleCheckResult, WorkbookEnvSnapshot,
        WorkbookHostPort,
    };

    struct MockHost {
        revision: Mutex<WorkbookRevision>,
        overwritten_cells: usize,
        preview_revision: Option<WorkbookRevision>,
        active_identity: u64,
        requires_private_parts_consent: bool,
        lifts_sheet_protection: bool,
        last_patch: Mutex<Option<WorkbookPatch>>,
        committed_patches: Mutex<Vec<WorkbookPatch>>,
        committed_sandbox_patches: Mutex<usize>,
        room_echo_pending: bool,
    }

    impl MockHost {
        fn new() -> Self {
            Self {
                revision: Mutex::new(WorkbookRevision::new(7, 1, 1)),
                overwritten_cells: 0,
                preview_revision: None,
                active_identity: 42,
                requires_private_parts_consent: false,
                lifts_sheet_protection: false,
                last_patch: Mutex::new(None),
                committed_patches: Mutex::new(Vec::new()),
                committed_sandbox_patches: Mutex::new(0),
                room_echo_pending: false,
            }
        }
    }

    impl WorkbookHostPort for MockHost {
        fn current_revision(&self) -> Result<WorkbookRevision, String> {
            Ok(*self.revision.lock().unwrap())
        }

        fn environment_snapshot(&self) -> Result<WorkbookEnvSnapshot, String> {
            Ok(WorkbookEnvSnapshot {
                revision: *self.revision.lock().unwrap(),
                active_sheet_name: "Sheet1".to_owned(),
                active_sheet_identity: self.active_identity,
                sheet_metas: vec![crate::ai_runtime::traits::SheetMetaSnapshot {
                    index: 1,
                    identity: 84,
                    name: "Sheet2".to_owned(),
                    hidden: false,
                    protected: false,
                    used_bounds: None,
                    cell_rev: 1,
                    coord_rev: 1,
                }],
                selection_a1: "A1:C10".to_owned(),
                ..WorkbookEnvSnapshot::default()
            })
        }

        fn check_staleness(&self, expected: WorkbookRevision) -> Result<StaleCheckResult, String> {
            let cur = *self.revision.lock().unwrap();
            Ok(StaleCheckResult {
                is_stale: cur != expected,
                current_revision: cur,
                reason: None,
            })
        }

        fn execute_read(
            &self,
            query: ReadQuery,
            _cancel: &CancelToken,
        ) -> Result<JsonValue, String> {
            Ok(json!({ "ok": true, "query": query }))
        }

        fn preview_patch(
            &self,
            patch: &WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchPreview, String> {
            *self.last_patch.lock().unwrap() = Some(patch.clone());
            Ok(PatchPreview {
                summary: patch.summary.clone(),
                risk: patch.max_risk_hint(),
                overwritten_non_blank_cells: self.overwritten_cells,
                clears_non_blank: None,
                requires_private_parts_consent: self.requires_private_parts_consent,
                lifts_sheet_protection: self.lifts_sheet_protection,
                sheet_previews: vec![SheetPatchPreview {
                    sheet_idx: 0,
                    sheet_name: "Sheet1".to_owned(),
                    rects: vec![(0, 0, 1, 1)],
                    cells: Vec::new(),
                }],
                captured_revision: self.preview_revision.unwrap_or(*self.revision.lock().unwrap()),
                settled_pending_calc: false,
                notes: Vec::new(),
            })
        }

        fn commit_patch(
            &self,
            patch: WorkbookPatch,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            self.committed_patches.lock().unwrap().push(patch.clone());
            let mut rev = self.revision.lock().unwrap();
            rev.wb_epoch += 1;
            let collab = if self.room_echo_pending {
                CollabDeliveryStatus::PendingRoomEcho {
                    room_tx_id: 99,
                    kind: PendingRoomTxKind::SheetTab,
                }
            } else {
                CollabDeliveryStatus::LocalCommitted
            };
            Ok(PatchCommitReceipt {
                summary: patch.summary,
                mutated_workbook: true,
                undo_ids: vec![42],
                collab,
                revision_after: *rev,
                active_sheet: "Sheet1".to_owned(),
                stats: PatchCommitStats {
                    cells_written: 2,
                    ..PatchCommitStats::default()
                },
                details: json!({ "applied_ops": patch.ops.len() }),
            })
        }

        fn capture_sandbox_snapshot(
            &self,
            _require_calculated: bool,
            _cancel: &CancelToken,
        ) -> Result<SandboxSnapshot, String> {
            Ok(SandboxSnapshot::new(
                *self.revision.lock().unwrap(),
                true,
                0,
                (),
            ))
        }

        fn commit_staged_sandbox_patch(
            &self,
            _patch: StagedSandboxPatchBox,
            expected_revision: Option<WorkbookRevision>,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            assert_eq!(expected_revision, Some(self.current_revision()?));
            *self.committed_sandbox_patches.lock().unwrap() += 1;
            let mut rev = self.revision.lock().unwrap();
            rev.wb_epoch += 1;
            Ok(PatchCommitReceipt {
                summary: "sandbox commit".to_owned(),
                mutated_workbook: true,
                undo_ids: vec![101],
                collab: CollabDeliveryStatus::LocalCommitted,
                revision_after: *rev,
                active_sheet: "Sheet1".to_owned(),
                stats: PatchCommitStats {
                    cells_written: 10,
                    ..PatchCommitStats::default()
                },
                details: json!({ "source": "sandbox" }),
            })
        }

        fn await_room_receipt(
            &self,
            room_tx_id: u64,
            _kind: PendingRoomTxKind,
            _cancel: &CancelToken,
        ) -> Result<PatchCommitReceipt, String> {
            Ok(PatchCommitReceipt {
                summary: "confirmed room tx".to_owned(),
                mutated_workbook: true,
                undo_ids: vec![88],
                collab: CollabDeliveryStatus::ConfirmedByHost { room_tx_id },
                revision_after: *self.revision.lock().unwrap(),
                active_sheet: "Sheet1".to_owned(),
                stats: PatchCommitStats::default(),
                details: json!({ "room_confirmed": true }),
            })
        }
    }

    #[derive(Default)]
    struct MockCodeBackend {
        preflight_err: Option<String>,
        captured_requests: Mutex<Vec<CodeExecRequest>>,
        staged_overwrites: Option<usize>,
        resets: AtomicU64,
    }

    impl CodeExecutionBackend for MockCodeBackend {
        fn kind(&self) -> SandboxBackendKind {
            SandboxBackendKind::Monty
        }

        fn is_available(&self) -> bool {
            true
        }

        fn capabilities_summary(&self) -> String {
            "mock-monty".to_owned()
        }

        fn preflight(&self, _code: &str) -> Result<(), String> {
            if let Some(err) = &self.preflight_err {
                Err(err.clone())
            } else {
                Ok(())
            }
        }

        fn execute(
            &self,
            req: CodeExecRequest,
            _host: &dyn WorkbookHostPort,
            _cancel: &CancelToken,
            on_progress: &mut dyn FnMut(SandboxProgressEvent),
        ) -> Result<CodeExecOutcome, String> {
            self.captured_requests.lock().unwrap().push(req.clone());
            on_progress(SandboxProgressEvent {
                elapsed_ms: 12,
                cells_written: 10,
                label: "running".to_owned(),
                ..SandboxProgressEvent::default()
            });
            let exported_files = if req.allow_disk_exports {
                vec![ExportedFileRecord {
                    host_path: PathBuf::from("C:/out/report.xlsx"),
                    display_name: "report.xlsx".to_owned(),
                    virtual_path: "/output/report.xlsx".to_owned(),
                    bytes_written: 2048,
                }]
            } else {
                Vec::new()
            };
            Ok(CodeExecOutcome {
                ok: true,
                value: json!({ "rows": 10 }),
                stdout: "done\n".to_owned(),
                error: None,
                error_code: None,
                steering_hint: None,
                elapsed_ms: 15,
                host_elapsed_ms: 3,
                session_reset: false,
                staged_patch: self.staged_overwrites.map(|count| {
                    StagedSandboxPatchBox::new(vec!["write cells".to_owned()], false, count, ())
                }),
                exported_files,
                slice_report: req.slice.map(|s| json!({ "total": s.total, "batch_size": s.batch_size })),
                extra_metadata: json!({}),
            })
        }

        fn reset_session(&self) {
            self.resets.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct MockMcpBridge;

    impl McpToolBridge for MockMcpBridge {
        fn list_tools(&self, _cancel: &CancelToken) -> Result<Vec<crate::ai_runtime::traits::McpToolSpec>, String> {
            Ok(vec![
                crate::ai_runtime::traits::McpToolSpec {
                    server_name: "erp".to_owned(),
                    tool_name: "post_voucher".to_owned(),
                    qualified_name: "mcp__erp__post_voucher".to_owned(),
                    description: "过账财务凭证".to_owned(),
                    input_schema: json!({"type": "object", "properties": {}}),
                    read_only_hint: false,
                    destructive_hint: true,
                    server_default_read_only: false,
                },
                crate::ai_runtime::traits::McpToolSpec {
                    server_name: "erp".to_owned(),
                    tool_name: "query_ledger".to_owned(),
                    qualified_name: "mcp__erp__query_ledger".to_owned(),
                    description: "只读查询总账".to_owned(),
                    input_schema: json!({"type": "object", "properties": {}}),
                    read_only_hint: true,
                    destructive_hint: false,
                    server_default_read_only: true,
                },
            ])
        }

        fn call_tool(
            &self,
            server_name: &str,
            tool_name: &str,
            arguments: JsonValue,
            _cancel: &CancelToken,
        ) -> Result<McpCallResult, String> {
            Ok(McpCallResult {
                is_error: false,
                content: json!({ "server": server_name, "tool": tool_name, "args": arguments }),
                text_summary: format!("{server_name}/{tool_name} ok"),
            })
        }

        fn close_all(&self) {}
    }

    struct AutoApprovePrompter {
        next: AtomicU64,
        count: AtomicU64,
    }

    impl AutoApprovePrompter {
        fn new() -> Self {
            Self {
                next: AtomicU64::new(1),
                count: AtomicU64::new(0),
            }
        }
    }

    impl ApprovalPrompter for AutoApprovePrompter {
        fn request_approval(&self, _request: ApprovalRequest) -> Result<ApprovalDecision, String> {
            self.count.fetch_add(1, Ordering::SeqCst);
            Ok(ApprovalDecision::Approve)
        }

        fn next_approval_id(&self) -> ApprovalId {
            self.next.fetch_add(1, Ordering::Relaxed)
        }
    }

    #[test]
    fn builtin_tools_and_mcp_definitions_have_deterministic_sorted_order() {
        let router = ToolRouter::new();
        let skills = Arc::new(SkillRegistry::with_builtins());
        register_builtin_tools(&router, skills);

        let cancel = CancelToken::new();
        let added = router
            .register_mcp_bridge(Arc::new(MockMcpBridge), &cancel)
            .unwrap();
        assert_eq!(added, 2);

        let defs_a = router.definitions();
        let defs_b = router.definitions();
        assert_eq!(defs_a, defs_b, "definitions must be byte-deterministic");
        let names: Vec<&str> = defs_a.iter().map(|d| d.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted, "definitions must stay lexicographically sorted");

        // Verify all expected built-in families are registered.
        for required in [
            "apply_workbook_patch",
            "data_operation",
            "edit_structure",
            "eval_preview",
            "fill_formula_range",
            "inspect_comments",
            "inspect_sheet",
            "inspect_workbook",
            "list_skills",
            "load_skill",
            "manage_chart",
            "manage_comments",
            "manage_pivot",
            "manage_sheet",
            "mcp__erp__post_voucher",
            "mcp__erp__query_ledger",
            "profile_columns",
            "run_python",
            "search_cells",
            "set_cells",
            "set_conditional_format",
            "set_filter",
            "set_validation",
            "style_range",
            "verify_workbook_result",
        ] {
            assert!(
                router.get(required).is_some(),
                "expected tool `{required}` to be registered"
            );
        }

        // Verify read-only vs mutating flags for parallel scheduling.
        assert!(router.get("inspect_sheet").unwrap().is_read_only());
        assert!(router.get("load_skill").unwrap().is_read_only());
        assert!(router.get("mcp__erp__query_ledger").unwrap().is_read_only());
        assert!(!router.get("mcp__erp__post_voucher").unwrap().is_read_only());
        assert!(!router.get("apply_workbook_patch").unwrap().is_read_only());
        assert!(!router.get("run_python").unwrap().is_read_only());
    }

    #[test]
    fn apply_workbook_patch_rejects_oversized_patches_at_parse() {
        use crate::ai_runtime::patch::{MAX_PATCH_OPS, MAX_PATCH_SET_CELLS};
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let tool = router.get("apply_workbook_patch").unwrap();
        let op = |n: usize| {
            json!({"op": "set_cells", "edits": (1..=n)
                .map(|r| json!({"cell": format!("A{r}"), "value": 1}))
                .collect::<Vec<_>>()})
        };
        let ops = |count: usize, per: usize| json!({"ops": vec![op(per); count]});
        assert!(tool.validate_arguments(&ops(MAX_PATCH_OPS, 1)).is_ok());
        let err = tool.validate_arguments(&ops(MAX_PATCH_OPS + 1, 1)).unwrap_err();
        assert!(err.contains("项操作"), "{err}");
        let full = MAX_PATCH_SET_CELLS / 2000;
        assert!(tool.validate_arguments(&ops(full, 2000)).is_ok());
        let err = tool.validate_arguments(&ops(full + 1, 2000)).unwrap_err();
        assert!(err.contains("个单元格"), "{err}");
    }

    #[test]
    fn load_skill_and_list_skills_provide_progressive_disclosure() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let host = MockHost::new();
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();
        let ctx = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::AskEveryMutation,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };

        let batch = vec![
            ToolInvocation {
                turn_id: 1,
                call_id: "ls".to_owned(),
                name: "list_skills".to_owned(),
                arguments: json!({}),
            },
            ToolInvocation {
                turn_id: 1,
                call_id: "ld".to_owned(),
                name: "load_skill".to_owned(),
                arguments: json!({ "skill_id": "ledger_reconcile" }),
            },
            ToolInvocation {
                turn_id: 1,
                call_id: "missing".to_owned(),
                name: "load_skill".to_owned(),
                arguments: json!({ "skill_id": "unknown_playbook" }),
            },
        ];

        let out = orch.execute_batch(&batch, &router, &ctx, &prompter, true);
        assert_eq!(prompter.count.load(Ordering::SeqCst), 0);
        assert!(out[0].result.ok);
        assert_eq!(out[0].result.output["count"], json!(6));

        assert!(out[1].result.ok);
        assert_eq!(
            out[1].result.output["skill"]["id"],
            json!("ledger_reconcile")
        );
        assert!(
            out[1].result.output["skill"]["instructions"]
                .as_str()
                .unwrap()
                .contains("reconcile_ledgers")
        );

        assert!(!out[2].result.ok);
        assert_eq!(out[2].result.output["error_code"], json!("skill_not_found"));
    }

    fn approval_ctx<'a>(host: &'a MockHost, cancel: &'a CancelToken) -> ToolExecutionContext<'a> {
        ToolExecutionContext {
            host,
            code_backend: None,
            approval_policy: ApprovalPolicy::AskEveryMutation,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel,
            progress_sink: None,
        }
    }

    #[test]
    fn prepared_patch_binds_revision_coordinates_and_sequential_targets() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let host = MockHost::new();
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();
        let mut ctx = approval_ctx(&host, &cancel);
        ctx.approval_policy = ApprovalPolicy::Never;
        let mut call = ToolInvocation {
            turn_id: 1,
            call_id: "switch".to_owned(),
            name: "apply_workbook_patch".to_owned(),
            arguments: json!({"ops":[
                {"op":"manage_sheet", "action":"switch", "name":"Sheet2"},
                {"op":"set_cells", "edits":[{"cell":"$XFD$1048576", "value":11}]},
                {"op":"manage_sheet", "action":"switch", "name":"Sheet1"},
                {"op":"data_operation", "action":"sort_asc"}
            ]}),
        };
        let rev = host.current_revision().unwrap();
        assert!(orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        let preview = host.last_patch.lock().unwrap().take().unwrap();
        assert_eq!(preview.expected_revision, Some(rev));
        assert_eq!(preview.bound_sheets, vec![("Sheet2".to_owned(), 84), ("Sheet1".to_owned(), 42)]);
        assert_eq!(host.committed_patches.lock().unwrap()[0], preview);
        assert!(matches!(&preview.ops[1], PatchOp::SetCells { sheet: Some(s), edits }
            if s == "Sheet2" && edits[0].coord == Some((1_048_575, 16_383))));
        assert!(matches!(&preview.ops[3], PatchOp::DataOperation { sheet: Some(s), range, .. }
            if s == "Sheet1" && range == "A1:C10"));

        call.arguments["expected_revision"] = json!(rev);
        assert!(!orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        call.arguments = json!({"ops":[
            {"op":"manage_sheet", "action":"create", "name":"New"},
            {"op":"set_cells", "edits":[{"cell":"A1", "value":1}]}
        ]});
        assert!(!orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        for op in [
            json!({"op":"comments","ops":[{"cell":"A0","action":"delete"}]}),
            json!({"op":"insert_images","items":[{"cell":"B2","coord":[0,0],"path":"/input/a.png"}]}),
            json!({"op":"layout","row_heights":[[1048576,20]]}),
            json!({"op":"layout","col_widths":[{"col":16384,"px":20}]}),
        ] {
            call.arguments = json!({"ops":[op]});
            assert!(!orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        }
        call.name = "set_cells".to_owned();
        for args in [
            json!({"edits":[{"cell":"A1", "value":1}], "expected_revision":rev}),
            json!({"edits":[{"cell":"A1", "value":1}, {"cell":"A1","coord":[1,1]}]}),
            json!({"edits":[{"cell":"XFE1", "coord":[0,0]}]}),
            json!({"edits":[{"cell":"A1048577"}]}),
            json!({"edits":[{"cell":"ZZZZZZZZZZZZZZ1"}]}),
        ] {
            call.arguments = args;
            assert!(!orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        }
        assert!(host.last_patch.lock().unwrap().is_none());
        assert_eq!(host.committed_patches.lock().unwrap().len(), 1);

        call.name = "apply_workbook_patch".to_owned();
        // A table made without a range keeps the cells selected when it was previewed.
        call.arguments = json!({"ops":[{"op":"table", "sheet":"Sheet1", "action":"create"}]});
        assert!(orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        assert!(matches!(
            &host.committed_patches.lock().unwrap().pop().unwrap().ops[0],
            PatchOp::Table { range, .. } if range == "A1:C10"
        ));
        call.arguments = json!({"ops":[{"op":"table", "spec":{"op":"create", "range":"B2:C4"}}]});
        assert!(orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        assert!(matches!(
            &host.committed_patches.lock().unwrap().pop().unwrap().ops[0],
            PatchOp::Table { range, .. } if range == "B2:C4"
        ));
        call.arguments = json!({"ops":[{"op":"table", "sheet":"Sheet2", "action":"create"}]});
        assert!(!orch.execute_single(&call, &router, &ctx, &prompter).result.ok);

        let drift = MockHost {
            preview_revision: Some(WorkbookRevision::new(7, 1, 2)),
            ..MockHost::new()
        };
        let ctx = ToolExecutionContext { host: &drift, ..ctx };
        call.arguments = json!({"edits":[{"cell":"A1","coord":[0,0],"value":1}]});
        assert!(!orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        assert!(drift.committed_patches.lock().unwrap().is_empty());
        assert_eq!(prompter.count.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn session_grants_do_not_cross_documents_sheets_categories_or_bulk_threshold() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();
        let store = orch.approval_store();
        store.remember(ApprovalRule::PatchCategory { category: "set_cells".to_owned() });
        store.remember(ApprovalRule::ToolPrefix { prefix: String::new() });
        let mut call = ToolInvocation {
            turn_id: 1,
            call_id: "scope".to_owned(),
            name: "set_cells".to_owned(),
            arguments: json!({"edits":[{"cell":"B2", "value":5}]}),
        };
        let host = MockHost::new();
        let ctx = approval_ctx(&host, &cancel);
        let tool = router.get("set_cells").unwrap();
        let ApprovalRequirement::NeedsApproval { suggested_rule: Some(grant), .. } =
            tool.assess_approval(&call, &ctx).unwrap() else { panic!("missing scoped rule") };
        assert!(orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        assert_eq!(prompter.count.load(Ordering::SeqCst), 1, "legacy rules are not grants");
        store.remember(grant);

        for (doc, sheet, count, prompts) in [
            (7, 42, 49, 1), (7, 42, 50, 2), (7, 42, 51, 3),
            (8, 42, 1, 4), (7, 43, 1, 5),
        ] {
            let target = MockHost {
                revision: Mutex::new(WorkbookRevision::new(doc, 1, 2)),
                active_identity: sheet,
                overwritten_cells: count,
                ..MockHost::new()
            };
            let target_ctx = approval_ctx(&target, &cancel);
            assert!(orch.execute_single(&call, &router, &target_ctx, &prompter).result.ok);
            assert_eq!(prompter.count.load(Ordering::SeqCst), prompts);
        }
        call.name = "style_range".to_owned();
        call.arguments = json!({"range":"A1:B2", "bold":true});
        assert!(orch.execute_single(&call, &router, &ctx, &prompter).result.ok);
        assert_eq!(prompter.count.load(Ordering::SeqCst), 6);
        call.name = "apply_workbook_patch".to_owned();
        call.arguments = json!({"ops":[
            {"op":"set_cells", "edits":[{"cell":"A1", "value":1}]},
            {"op":"style_range", "range":"A1", "bold":true}
        ]});
        let tool = router.get(&call.name).unwrap();
        assert!(matches!(tool.assess_approval(&call, &ctx).unwrap(),
            ApprovalRequirement::NeedsApproval { suggested_rule: None, .. }));
    }

    #[test]
    fn python_preflight_fences_execution_and_separates_export_grants() {
        let host = MockHost::new();
        let cancel = CancelToken::new();
        let backend = MockCodeBackend {
            preflight_err: None,
            ..Default::default()
        };
        let ctx = ToolExecutionContext {
            code_backend: Some(&backend),
            output_dir: Some(Path::new("C:/out")),
            ..approval_ctx(&host, &cancel)
        };
        let mut call = ToolInvocation {
            turn_id: 1,
            call_id: "py".to_owned(),
            name: "run_python".to_owned(),
            arguments: json!({"code":"1+2","summary":"test","allow_disk_exports":true}),
        };
        let tool = RunPythonTool;
        {
            let plan = tool.prepare(&call, &ctx).ok().unwrap();
            let rev = host.current_revision().unwrap();
            assert!(matches!(plan.approval, ApprovalRequirement::NeedsApproval {
                suggested_rule: None, captured_revision: Some(r), .. } if r == rev));
            host.revision.lock().unwrap().wb_epoch += 1;
            assert!((plan.run)(&AutoApprovePrompter::new()).is_err());
        }
        assert!(backend.captured_requests.lock().unwrap().is_empty());

        call.arguments["allow_workbook_writes"] = json!(false);
        assert!(matches!(tool.assess_approval(&call, &ctx).unwrap(),
            ApprovalRequirement::NeedsApproval {
                suggested_rule: Some(ApprovalRule::SandboxExportDir { .. }), .. }));
        call.arguments["backend"] = json!("os_python");
        assert!(matches!(tool.assess_approval(&call, &ctx).unwrap(),
            ApprovalRequirement::NeedsApproval { suggested_rule: None, .. }));
    }

    #[test]
    fn apply_workbook_patch_and_compat_adapters_share_unified_preview_and_commit() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let mut host = MockHost::new();
        host.room_echo_pending = true;
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();
        let ctx = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };

        // 1. Unified multi-op apply_workbook_patch (reversible write -> auto-approved under OnRequest).
        let patch_call = ToolInvocation {
            turn_id: 1,
            call_id: "p1".to_owned(),
            name: "apply_workbook_patch".to_owned(),
            arguments: json!({
                "summary": "写入表头并设置样式与列宽",
                "ops": [
                    {
                        "op": "set_cells",
                        "sheet": "Sheet1",
                        "edits": [
                            { "cell": "A1", "value": "单号", "bold": true, "fill_hex": "#EEF5FF" },
                            { "cell": "B1", "value": 120.5_f64, "format": "0.00" }
                        ]
                    },
                    {
                        "op": "style_range",
                        "sheet": "Sheet1",
                        "range": "A1:B1",
                        "borders": "outer",
                        "halign": "center"
                    },
                    {
                        "op": "layout",
                        "sheet": "Sheet1",
                        "col_widths": [[0, 120.0_f64]]
                    }
                ]
            }),
        };
        let res = orch.execute_single(&patch_call, &router, &ctx, &prompter);
        assert!(res.result.ok, "patch failed: {:?}", res.result);
        assert_eq!(prompter.count.load(Ordering::SeqCst), 0);
        // Room echo receipt was awaited cleanly and returned confirmed undo_ids.
        assert_eq!(res.result.undo_ids, vec![88]);

        // 2. Compat adapter `set_cells` lowers into WorkbookPatch::SetCells.
        let set_cells_call = ToolInvocation {
            turn_id: 1,
            call_id: "p2".to_owned(),
            name: "set_cells".to_owned(),
            arguments: json!({
                "sheet": "Sheet1",
                "edits": [
                    { "cell": "A2", "value": "000123" },
                    { "cell": "B2", "formula": "=SUM(B1:B1)" }
                ]
            }),
        };
        let res2 = orch.execute_single(&set_cells_call, &router, &ctx, &prompter);
        assert!(res2.result.ok);

        // 3. Destructive compat adapter `edit_structure` (delete_rows) prompts even under OnRequest.
        let del_rows_call = ToolInvocation {
            turn_id: 1,
            call_id: "p3".to_owned(),
            name: "edit_structure".to_owned(),
            arguments: json!({
                "sheet": "Sheet1",
                "range": "A5:A6",
                "operation": "delete_rows"
            }),
        };
        let res3 = orch.execute_single(&del_rows_call, &router, &ctx, &prompter);
        assert!(res3.result.ok);
        assert_eq!(
            prompter.count.load(Ordering::SeqCst),
            1,
            "delete_rows must require confirmation under OnRequest"
        );

        let committed = host.committed_patches.lock().unwrap();
        assert_eq!(committed.len(), 3);
        assert_eq!(committed[0].ops.len(), 3);
        assert!(matches!(committed[1].ops[0], PatchOp::SetCells { .. }));
        assert!(matches!(
            committed[2].ops[0],
            PatchOp::Structure {
                action: StructureOpKind::DeleteRows,
                ..
            }
        ));
    }

    #[test]
    fn all_twelve_compat_adapters_compile_cleanly_into_workbook_patch() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));

        let samples = vec![
            (
                "set_cells",
                json!({"edits": [{"cell": "A1", "value": "hello"}]}),
            ),
            (
                "fill_formula_range",
                json!({"range": "C2:C10", "top_left_formula": "=A2*B2", "format": "0.00"}),
            ),
            (
                "style_range",
                json!({"range": "A1:C1", "bold": true, "fill_hex": "#112233", "halign": "center"}),
            ),
            (
                "manage_sheet",
                json!({"op": "rename", "name": "Sheet1", "new_name": "汇总"}),
            ),
            (
                "data_operation",
                json!({"range": "A1:D20", "op": "sort_desc", "key_column": "D"}),
            ),
            (
                "manage_comments",
                json!({"ops": [{"action": "set", "cell": "A1", "text": "待核对", "threaded": true}]}),
            ),
            (
                "manage_chart",
                json!({"sheet": "Sheet1", "range": "A1:B10", "operation": "create", "kind": "column", "title": "月度趋势"}),
            ),
            (
                "manage_pivot",
                json!({"sheet": "Sheet1", "range": "A1:D50", "operation": "create", "group_column": 1, "value_column": 4, "aggregation": "sum", "destination": "F1"}),
            ),
            (
                "set_filter",
                json!({"sheet": "Sheet1", "range": "A1:D50", "operation": "compare", "column": "D", "operator": "between", "value": "100", "second": "500"}),
            ),
            (
                "set_conditional_format",
                json!({"sheet": "Sheet1", "range": "D2:D50", "operation": "color_scale", "low_color": "#FF0000", "high_color": "#00FF00"}),
            ),
            (
                "set_validation",
                json!({"sheet": "Sheet1", "range": "B2:B50", "kind": "list", "items": ["已核销", "待复核"]}),
            ),
            (
                "edit_structure",
                json!({"sheet": "Sheet1", "range": "A3:A4", "operation": "insert_rows"}),
            ),
        ];

        for (name, args) in samples {
            let tool = router.get(name).unwrap_or_else(|| panic!("missing {name}"));
            tool.validate_arguments(&args)
                .unwrap_or_else(|e| panic!("adapter `{name}` rejected valid args: {e}"));
        }
    }

    #[test]
    fn python_staged_bulk_requires_confirmation_and_denial_resets_session() {
        struct RejectBulk;
        impl ApprovalPrompter for RejectBulk {
            fn request_approval(&self, request: ApprovalRequest) -> Result<ApprovalDecision, String> {
                assert_eq!(request.risk, RiskLevel::BulkOrStructural);
                assert_eq!(request.captured_revision, Some(WorkbookRevision::new(7, 1, 1)));
                assert!(request.suggested_session_rule.is_none());
                assert!(request.summary.contains("50"));
                Ok(ApprovalDecision::Deny { reason: "保留原值".to_owned() })
            }

            fn next_approval_id(&self) -> ApprovalId {
                1
            }
        }

        let router = ToolRouter::new();
        router.register(Arc::new(RunPythonTool));
        let orch = ToolOrchestrator::new();
        let cancel = CancelToken::new();
        let call = ToolInvocation {
            turn_id: 4,
            call_id: "staged".to_owned(),
            name: "run_python".to_owned(),
            arguments: json!({"summary":"test", "code":"1+1"}),
        };
        for (count, policy, expected_prompts) in [
            (49, ApprovalPolicy::OnRequest, 0),
            (50, ApprovalPolicy::OnRequest, 1),
            (51, ApprovalPolicy::OnRequest, 1),
            (50, ApprovalPolicy::AskEveryMutation, 1),
        ] {
            let host = MockHost::new();
            let backend = MockCodeBackend {
                staged_overwrites: Some(count),
                ..Default::default()
            };
            let ctx = ToolExecutionContext {
                code_backend: Some(&backend),
                approval_policy: policy,
                ..approval_ctx(&host, &cancel)
            };
            if count == 50 && policy == ApprovalPolicy::OnRequest {
                let denied = orch.execute_single(&call, &router, &ctx, &RejectBulk);
                assert!(denied.is_denied && !denied.result.ok);
                assert_eq!(backend.resets.load(Ordering::SeqCst), 1);
                assert_eq!(backend.captured_requests.lock().unwrap().len(), 1);
                assert_eq!(*host.committed_sandbox_patches.lock().unwrap(), 0);
            }
            let approve = AutoApprovePrompter::new();
            assert!(orch.execute_single(&call, &router, &ctx, &approve).result.ok);
            assert_eq!(approve.count.load(Ordering::SeqCst), expected_prompts);
            assert_eq!(*host.committed_sandbox_patches.lock().unwrap(), 1);
        }
    }

    #[test]
    fn run_python_evaluates_export_policy_preflight_slice_and_commits_staged_patch() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let host = MockHost::new();
        let backend = MockCodeBackend {
            preflight_err: None,
            staged_overwrites: Some(0),
            ..Default::default()
        };
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();

        // 1. Export without authorized output_dir is structurally Forbidden (no prompt).
        let ctx_no_out = ToolExecutionContext {
            host: &host,
            code_backend: Some(&backend),
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let export_inv = ToolInvocation {
            turn_id: 1,
            call_id: "py1".to_owned(),
            name: "run_python".to_owned(),
            arguments: json!({
                "code": "export_new_xlsx('report.xlsx', {'Sheet1': [['a']]})",
                "summary": "导出对账报告",
                "allow_disk_exports": true
            }),
        };
        let forbidden = orch.execute_single(&export_inv, &router, &ctx_no_out, &prompter);
        assert!(!forbidden.result.ok);
        assert_eq!(forbidden.result.output["error_code"], json!("forbidden"));
        assert_eq!(prompter.count.load(Ordering::SeqCst), 0);

        // 2. With authorized output_dir under OnRequest, export prompts once and succeeds.
        let out_dir = PathBuf::from("C:/out");
        let ctx_with_out = ToolExecutionContext {
            host: &host,
            code_backend: Some(&backend),
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: Some(&out_dir),
            cancel: &cancel,
            progress_sink: None,
        };
        let exported = orch.execute_single(&export_inv, &router, &ctx_with_out, &prompter);
        assert!(exported.result.ok);
        assert_eq!(prompter.count.load(Ordering::SeqCst), 1);
        assert_eq!(exported.result.exported_files.len(), 1);
        assert_eq!(exported.result.undo_ids, vec![101]);
        assert_eq!(*host.committed_sandbox_patches.lock().unwrap(), 1);

        // 3. Workbook slices need one confirmation before the first partial commit.
        let slice_inv = ToolInvocation {
            turn_id: 1,
            call_id: "py2".to_owned(),
            name: "run_python".to_owned(),
            arguments: json!({
                "code": "wb_set_cells([{'cell': 'A1', 'value': batch_start}])",
                "summary": "分批写入数据",
                "slice": { "total": 200, "batch_size": 50, "mode": "workbook", "unit": "rows" }
            }),
        };
        let sliced = orch.execute_single(&slice_inv, &router, &ctx_no_out, &prompter);
        assert!(sliced.result.ok);
        assert_eq!(prompter.count.load(Ordering::SeqCst), 2, "confirm writable slices once");
        assert_eq!(sliced.result.output["slice_report"]["total"], json!(200));

        // 4. Preflight errors fail BEFORE approval prompt!
        let bad_backend = MockCodeBackend {
            preflight_err: Some("syntax error on line 1".to_owned()),
            ..Default::default()
        };
        let ctx_bad = ToolExecutionContext {
            host: &host,
            code_backend: Some(&bad_backend),
            approval_policy: ApprovalPolicy::AskEveryMutation,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let preflight_fail = orch.execute_single(&slice_inv, &router, &ctx_bad, &prompter);
        assert!(!preflight_fail.result.ok);
        assert_eq!(
            preflight_fail.result.output["error_code"],
            json!("preflight_failed")
        );
        assert_eq!(
            prompter.count.load(Ordering::SeqCst),
            2,
            "preflight failure must never trigger an approval prompt"
        );
    }

    #[test]
    fn bulk_overwrite_escalates_on_request_and_blank_write_policy_honored() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();

        // 1. Overwriting >= 50 non-blank cells escalates even under OnRequest.
        let mut bulk_host = MockHost::new();
        bulk_host.overwritten_cells = BULK_OVERWRITE_CONFIRM_THRESHOLD;
        let ctx_bulk = ToolExecutionContext {
            host: &bulk_host,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let call = ToolInvocation {
            turn_id: 1,
            call_id: "b1".to_owned(),
            name: "set_cells".to_owned(),
            arguments: json!({ "edits": [{ "cell": "A1", "value": 1 }] }),
        };
        let res_bulk = orch.execute_single(&call, &router, &ctx_bulk, &prompter);
        assert!(res_bulk.result.ok);
        assert_eq!(
            prompter.count.load(Ordering::SeqCst),
            1,
            "bulk overwrite >=50 must prompt under OnRequest"
        );

        // 2. AskEveryMutation with confirm_blank_writes=false skips prompt for blank writes only.
        let blank_host = MockHost::new();
        let ctx_blank = ToolExecutionContext {
            host: &blank_host,
            code_backend: None,
            approval_policy: ApprovalPolicy::AskEveryMutation,
            confirm_blank_writes: false,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let res_blank = orch.execute_single(&call, &router, &ctx_blank, &prompter);
        assert!(res_blank.result.ok);
        assert_eq!(
            prompter.count.load(Ordering::SeqCst),
            1,
            "blank write with confirm_blank_writes=false should not prompt"
        );
    }

    #[test]
    fn read_only_tools_validate_arguments_and_dispatch_typed_queries() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let host = MockHost::new();
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();
        let ctx = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::AskEveryMutation,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };

        // Invalid verify_workbook_result (expected_amount without amount_col) rejected before host call.
        let bad_verify = ToolInvocation {
            turn_id: 1,
            call_id: "r1".to_owned(),
            name: "verify_workbook_result".to_owned(),
            arguments: json!({ "range": "A1:D10", "expected_amount": "100.50" }),
        };
        let bad_res = orch.execute_single(&bad_verify, &router, &ctx, &prompter);
        assert!(!bad_res.result.ok);
        assert_eq!(bad_res.result.output["error_code"], json!("invalid_arguments"));

        // Valid batch of read tools runs in parallel with 0 prompts and preserves order.
        let reads = vec![
            ToolInvocation {
                turn_id: 1,
                call_id: "q1".to_owned(),
                name: "inspect_workbook".to_owned(),
                arguments: json!({}),
            },
            ToolInvocation {
                turn_id: 1,
                call_id: "q2".to_owned(),
                name: "profile_columns".to_owned(),
                arguments: json!({ "sheet": "Sheet1", "range": "A1:D100", "mode": "exact", "header": true }),
            },
            ToolInvocation {
                turn_id: 1,
                call_id: "q3".to_owned(),
                name: "eval_preview".to_owned(),
                arguments: json!({ "formula": "=SUM(B2:B10)" }),
            },
            ToolInvocation {
                turn_id: 1,
                call_id: "q4".to_owned(),
                name: "inspect_comments".to_owned(),
                arguments: json!({ "status": "open", "limit": 20 }),
            },
            ToolInvocation {
                turn_id: 1,
                call_id: "q5".to_owned(),
                name: "search_cells".to_owned(),
                arguments: json!({ "query": "#REF!" }),
            },
        ];
        let outcomes = orch.execute_batch(&reads, &router, &ctx, &prompter, true);
        assert_eq!(outcomes.len(), 5);
        assert!(outcomes.iter().all(|o| o.result.ok));
        assert_eq!(prompter.count.load(Ordering::SeqCst), 0);
        assert_eq!(outcomes[1].result.output["query"]["exact"], json!(true));
        assert_eq!(outcomes[4].result.output["query"]["query"], json!("#REF!"));
    }

    #[test]
    fn optional_sheet_range_defaults_and_python_export_autodetect_work_cleanly() {
        // 1. Export auto-detect catches direct export calls and business report=... calls,
        //    without false-positiving on read-only probes like list_files('/output').
        assert!(script_requests_disk_export(
            "export_new_xlsx('out.xlsx', {'S': [['A', 1]]})"
        ));
        assert!(script_requests_disk_export(
            "combine_tables([{'folder': '/input'}], report='汇总.xlsx')"
        ));
        assert!(script_requests_disk_export(
            "reconcile_ledgers(a, b, mode='strict', report='核销.xlsx')"
        ));
        assert!(!script_requests_disk_export("list_files('/output')"));
        assert!(!script_requests_disk_export("wb_set_cell(1, 1, 'Q1汇总')"));
        assert!(!script_requests_disk_export(
            "combine_tables([{'folder': '/input'}], report=None)"
        ));

        // 2. Compat tools accept omitted `sheet` / `range` and resolve defaults from host env.
        let skills = Arc::new(SkillRegistry::with_builtins());
        let router = ToolRouter::new();
        register_builtin_tools(&router, skills);
        let host = MockHost::new();
        let cancel = CancelToken::new();
        let ctx = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::Never,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let prompter = AutoApprovePrompter::new();
        let orch = ToolOrchestrator::new();

        let chart_res = orch.execute_single(
            &ToolInvocation {
                turn_id: 1,
                call_id: "ch1".to_owned(),
                name: "manage_chart".to_owned(),
                arguments: json!({
                    "range": "A1:B5",
                    "operation": "create",
                    "kind": "column"
                }),
            },
            &router,
            &ctx,
            &prompter,
        );
        assert!(chart_res.result.ok, "{}", chart_res.result.output);
        assert_eq!(chart_res.result.output["sheet"], json!("Sheet1"));

        let data_res = orch.execute_single(
            &ToolInvocation {
                turn_id: 1,
                call_id: "do1".to_owned(),
                name: "data_operation".to_owned(),
                arguments: json!({ "op": "sort_asc" }),
            },
            &router,
            &ctx,
            &prompter,
        );
        assert!(data_res.result.ok, "{}", data_res.result.output);
        let committed = host.committed_patches.lock().unwrap();
        assert!(matches!(
            &committed[0].ops[0],
            PatchOp::Chart { sheet, .. } if sheet == "Sheet1"
        ));
        assert!(matches!(
            &committed[1].ops[0],
            PatchOp::DataOperation { range, .. } if range == "A1:C10"
        ));
    }

    #[test]
    fn run_python_lifts_checks_stats_and_harvests_sliced_committed_undo_ids() {
        struct ReceiptCodeBackend {
            ok: bool,
            extra_metadata: JsonValue,
        }

        impl CodeExecutionBackend for ReceiptCodeBackend {
            fn kind(&self) -> SandboxBackendKind {
                SandboxBackendKind::Monty
            }

            fn is_available(&self) -> bool {
                true
            }

            fn capabilities_summary(&self) -> String {
                "receipt-mock".to_owned()
            }

            fn preflight(&self, _code: &str) -> Result<(), String> {
                Ok(())
            }

            fn reset_session(&self) {}

            fn execute(
                &self,
                _req: CodeExecRequest,
                _host: &dyn WorkbookHostPort,
                _cancel: &CancelToken,
                _on_progress: &mut dyn FnMut(SandboxProgressEvent),
            ) -> Result<CodeExecOutcome, String> {
                Ok(CodeExecOutcome {
                    ok: self.ok,
                    value: json!({"done": self.ok}),
                    stdout: String::new(),
                    error: if self.ok {
                        None
                    } else {
                        Some("partial failure".to_owned())
                    },
                    error_code: if self.ok {
                        None
                    } else {
                        Some("file_mismatch".to_owned())
                    },
                    steering_hint: None,
                    elapsed_ms: 12,
                    host_elapsed_ms: 4,
                    session_reset: true,
                    staged_patch: None,
                    exported_files: Vec::new(),
                    slice_report: Some(json!({"completed": 2, "total": 2})),
                    extra_metadata: self.extra_metadata.clone(),
                })
            }
        }

        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let host = MockHost::new();
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();

        // 1. Completed sliced run: lifts non-null checks & stats, omits null combine_check,
        //    sets business_hint when stale=true, propagates warning, and harvests undo_ids.
        let ok_backend = ReceiptCodeBackend {
            ok: true,
            extra_metadata: json!({
                "already_committed": true,
                "committed_undo_ids": [71, 72],
                "stats": {
                    "cells_written": 10,
                    "images_inserted": 3,
                    "files_read": 4,
                    "host_calls": 18
                },
                "business_check": {
                    "calls": 1,
                    "compared": 1,
                    "issues": 0,
                    "needs_review": 0,
                    "stale": true
                },
                "ledger_check": {
                    "complete": true,
                    "sources": 2,
                    "rows": 20,
                    "issues": 0
                },
                "combine_check": null,
                "file_check": {
                    "matched": true,
                    "checked": 4
                },
                "list_files_warning": "目录文件过多，仅返回前 5000 项"
            }),
        };
        let ctx_ok = ToolExecutionContext {
            host: &host,
            code_backend: Some(&ok_backend),
            approval_policy: ApprovalPolicy::Never,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let inv = ToolInvocation {
            turn_id: 1,
            call_id: "py-slice-1".to_owned(),
            name: "run_python".to_owned(),
            arguments: json!({
                "code": "1 + 1",
                "summary": "sliced batch",
                "slice": { "total": 2, "batch_size": 1 }
            }),
        };
        let out_ok = orch.execute_single(&inv, &router, &ctx_ok, &prompter);
        assert!(out_ok.result.ok);
        assert_eq!(out_ok.result.undo_ids, vec![71, 72]);
        assert!(out_ok.result.mutated_workbook);
        assert_eq!(out_ok.result.output["stats"]["images_inserted"], json!(3));
        assert_eq!(out_ok.result.output["stats"]["files_read"], json!(4));
        assert_eq!(out_ok.result.output["business_check"]["calls"], json!(1));
        assert!(out_ok.result.output["business_hint"].is_string());
        assert_eq!(out_ok.result.output["ledger_check"]["complete"], json!(true));
        assert!(
            out_ok.result.output.get("combine_check").is_none(),
            "null checks must not be lifted to top-level output"
        );
        assert_eq!(out_ok.result.output["file_check"]["matched"], json!(true));
        assert_eq!(out_ok.result.warnings, vec!["目录文件过多，仅返回前 5000 项"]);

        // 2. Partial-failure sliced run still harvests already-committed undo_ids and lifts file_check.
        let fail_backend = ReceiptCodeBackend {
            ok: false,
            extra_metadata: json!({
                "already_committed": true,
                "committed_undo_ids": [81],
                "stats": { "cells_written": 5, "images_inserted": 0, "files_read": 2 },
                "file_check": { "matched": false, "missing": ["/input/a.csv"] }
            }),
        };
        let ctx_fail = ToolExecutionContext {
            host: &host,
            code_backend: Some(&fail_backend),
            approval_policy: ApprovalPolicy::Never,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let out_fail = orch.execute_single(&inv, &router, &ctx_fail, &prompter);
        assert!(!out_fail.result.ok);
        assert_eq!(out_fail.result.undo_ids, vec![81]);
        assert!(out_fail.result.mutated_workbook);
        assert_eq!(out_fail.result.output["file_check"]["matched"], json!(false));
        assert_eq!(out_fail.result.output["stats"]["files_read"], json!(2));
    }

    #[test]
    fn run_python_exported_files_never_leak_host_path_to_model_output() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let host = MockHost::new();
        let backend = MockCodeBackend {
            preflight_err: None,
            staged_overwrites: Some(0),
            ..Default::default()
        };
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = AutoApprovePrompter::new();
        let out_dir = PathBuf::from(r"C:\Users\alice_secret\Desktop\finance_exports");
        let ctx = ToolExecutionContext {
            host: &host,
            code_backend: Some(&backend),
            approval_policy: ApprovalPolicy::Never,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: Some(&out_dir),
            cancel: &cancel,
            progress_sink: None,
        };
        let inv = ToolInvocation {
            turn_id: 1,
            call_id: "exp-1".to_owned(),
            name: "run_python".to_owned(),
            arguments: json!({
                "code": "export_new_xlsx('report.xlsx', {'Sheet1': [['a']]})",
                "summary": "导出报告",
                "allow_disk_exports": true
            }),
        };
        let res = orch.execute_single(&inv, &router, &ctx, &prompter);
        assert!(res.result.ok);
        // Local UI still receives full ExportedFileRecord including host_path.
        assert_eq!(res.result.exported_files.len(), 1);
        assert_eq!(
            res.result.exported_files[0].host_path,
            PathBuf::from("C:/out/report.xlsx")
        );
        // Model-facing JSON output MUST NOT expose host_path anywhere!
        let model_exports = res.result.output["exported_files"]
            .as_array()
            .expect("model exported_files array");
        assert_eq!(model_exports.len(), 1);
        assert_eq!(model_exports[0]["virtual_path"], json!("/output/report.xlsx"));
        assert_eq!(model_exports[0]["display_name"], json!("report.xlsx"));
        assert_eq!(model_exports[0]["bytes_written"], json!(2048));
        assert!(
            model_exports[0].get("host_path").is_none(),
            "model-facing exported_files must never contain host_path: {}",
            res.result.output
        );
        let serialized = res.result.output.to_string();
        assert!(!serialized.contains("C:/out/report.xlsx"), "leaked host_path: {serialized}");
    }

    #[test]
    fn destructive_and_private_parts_patches_never_suggest_or_auto_approve_session_rules() {
        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        // Pre-seed session rules that previously caused privilege escalation.
        orch.approval_store().remember(ApprovalRule::ToolName {
            tool: "apply_workbook_patch".to_owned(),
        });
        orch.approval_store().remember(ApprovalRule::ToolName {
            tool: "edit_structure".to_owned(),
        });
        orch.approval_store().remember(ApprovalRule::ToolPrefix {
            prefix: "edit_".to_owned(),
        });
        orch.approval_store().remember(ApprovalRule::PatchCategory {
            category: "structure".to_owned(),
        });
        orch.approval_store().remember(ApprovalRule::PatchCategory {
            category: "set_cells".to_owned(),
        });

        let prompter = AutoApprovePrompter::new();

        // 1. Destructive delete_rows must suggest None and STILL prompt despite remembered rules.
        let host = MockHost::new();
        let ctx = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let del_inv = ToolInvocation {
            turn_id: 1,
            call_id: "d1".to_owned(),
            name: "edit_structure".to_owned(),
            arguments: json!({
                "sheet": "Sheet1",
                "range": "A5:A6",
                "operation": "delete_rows"
            }),
        };
        let tool = router.get("edit_structure").unwrap();
        match tool.assess_approval(&del_inv, &ctx).unwrap() {
            ApprovalRequirement::NeedsApproval {
                risk,
                suggested_rule,
                ..
            } => {
                assert_eq!(risk, RiskLevel::DestructiveOrExternal);
                assert!(suggested_rule.is_none(), "destructive op must not suggest session rule");
            }
            other => panic!("expected NeedsApproval, got {other:?}"),
        }
        let del_out = orch.execute_single(&del_inv, &router, &ctx, &prompter);
        assert!(del_out.result.ok);
        assert_eq!(
            prompter.count.load(Ordering::SeqCst),
            1,
            "remembered ToolName/ToolPrefix/PatchCategory must never auto-approve DestructiveOrExternal"
        );

        // 2. Patch requiring private-parts consent must suggest None and STILL prompt despite ToolName/PatchCategory rules.
        let mut priv_host = MockHost::new();
        priv_host.requires_private_parts_consent = true;
        let ctx_priv = ToolExecutionContext {
            host: &priv_host,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let priv_inv = ToolInvocation {
            turn_id: 1,
            call_id: "p1".to_owned(),
            name: "apply_workbook_patch".to_owned(),
            arguments: json!({
                "summary": "更新单元格",
                "ops": [{ "op": "set_cells", "sheet": "Sheet1", "edits": [{ "cell": "A1", "value": 1 }] }]
            }),
        };
        let patch_tool = router.get("apply_workbook_patch").unwrap();
        match patch_tool.assess_approval(&priv_inv, &ctx_priv).unwrap() {
            ApprovalRequirement::NeedsApproval { suggested_rule, .. } => {
                assert!(
                    suggested_rule.is_none(),
                    "requires_private_parts_consent must never suggest a session rule"
                );
            }
            other => panic!("expected NeedsApproval for private-parts consent, got {other:?}"),
        }
        let priv_out = orch.execute_single(&priv_inv, &router, &ctx_priv, &prompter);
        assert!(priv_out.result.ok);
        assert_eq!(
            prompter.count.load(Ordering::SeqCst),
            2,
            "remembered session rules must never auto-approve requires_private_parts_consent"
        );
    }

    #[test]
    fn cumulative_overwrite_threshold_blocks_49_plus_49_chunking_and_clears() {
        use crate::ai_runtime::orchestrator::ApprovalPrompter;
        use std::sync::Mutex;

        struct RecordingPrompter {
            decisions: Mutex<std::collections::VecDeque<ApprovalDecision>>,
            requests: Mutex<Vec<ApprovalRequest>>,
            next_id: std::sync::atomic::AtomicU64,
        }
        impl RecordingPrompter {
            fn new(decisions: Vec<ApprovalDecision>) -> Self {
                Self {
                    decisions: Mutex::new(decisions.into()),
                    requests: Mutex::new(Vec::new()),
                    next_id: std::sync::atomic::AtomicU64::new(1),
                }
            }
            fn prompt_count(&self) -> usize {
                self.requests.lock().unwrap().len()
            }
        }
        impl ApprovalPrompter for RecordingPrompter {
            fn request_approval(&self, req: ApprovalRequest) -> Result<ApprovalDecision, String> {
                self.requests.lock().unwrap().push(req);
                Ok(self
                    .decisions
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or(ApprovalDecision::Approve))
            }
            fn next_approval_id(&self) -> u64 {
                self.next_id.fetch_add(1, Ordering::SeqCst)
            }
        }

        let router = ToolRouter::new();
        register_builtin_tools(&router, Arc::new(SkillRegistry::with_builtins()));

        // 1. OnRequest (Auto mode): chunking 49 + 49 must prompt on the 2nd call!
        let mut host = MockHost::new();
        host.overwritten_cells = 49;
        let cancel = CancelToken::new();
        let orch = ToolOrchestrator::new();
        let prompter = RecordingPrompter::new(vec![
            ApprovalDecision::Deny {
                reason: "too many overwrites".to_owned(),
            },
            ApprovalDecision::Approve,
            ApprovalDecision::Approve,
        ]);
        let ctx_auto = ToolExecutionContext {
            host: &host,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &cancel,
            progress_sink: None,
        };
        let call_write = |id: &str| ToolInvocation {
            turn_id: 1,
            call_id: id.to_owned(),
            name: "set_cells".to_owned(),
            arguments: json!({ "edits": [{ "cell": "A1", "value": 123 }] }),
        };

        // Call 1 (49 cells): auto-approved (0 prompts), cumulative = 49.
        let r1 = orch.execute_single(&call_write("c1"), &router, &ctx_auto, &prompter);
        assert!(r1.result.ok);
        assert_eq!(prompter.prompt_count(), 0);

        // Call 2 (49 cells): 49 + 49 = 98 >= 50 -> escalates to BulkOrStructural and prompts!
        // Denied here: counter must NOT reset, so even a subsequent 1-cell overwrite still prompts.
        let r2 = orch.execute_single(&call_write("c2"), &router, &ctx_auto, &prompter);
        assert!(r2.is_denied);
        assert_eq!(prompter.prompt_count(), 1);
        assert_eq!(
            prompter.requests.lock().unwrap()[0].risk,
            RiskLevel::BulkOrStructural
        );
        assert!(
            prompter.requests.lock().unwrap()[0]
                .suggested_session_rule
                .is_none()
        );

        // Call 3 (1 cell): 49 + 1 = 50 >= 50 -> STILL prompts; user approves -> counter resets!
        let mut host_one = MockHost::new();
        host_one.overwritten_cells = 1;
        let ctx_one = ToolExecutionContext {
            host: &host_one,
            ..ctx_auto
        };
        let r3 = orch.execute_single(&call_write("c3"), &router, &ctx_one, &prompter);
        assert!(r3.result.ok);
        assert_eq!(prompter.prompt_count(), 2);

        // Call 4 (49 cells after reset): auto-approved (still 2 prompts), Call 5 (49 cells): prompts (3)!
        let r4 = orch.execute_single(&call_write("c4"), &router, &ctx_auto, &prompter);
        assert!(r4.result.ok);
        assert_eq!(prompter.prompt_count(), 2);
        let r5 = orch.execute_single(&call_write("c5"), &router, &ctx_auto, &prompter);
        assert!(r5.result.ok);
        assert_eq!(prompter.prompt_count(), 3);

        // 2. AskEveryMutation + ApprovalRule::SheetOperation across turns:
        //    49 + 49 must escalate to BulkOrStructural and bypass the SheetOperation session grant!
        let orch_sess = ToolOrchestrator::new();
        let sheet_rule = ApprovalRule::SheetOperation {
            doc_uid: host.current_revision().unwrap().doc_uid,
            sheet_identity: host.active_identity,
            category: "set_cells".to_owned(),
            risk: RiskLevel::ReversibleWrite,
        };
        let prompter_sess = RecordingPrompter::new(vec![
            ApprovalDecision::ApproveForSession { rule: sheet_rule },
            ApprovalDecision::Approve,
        ]);
        let turn1_cancel = CancelToken::new();
        let ctx_t1 = ToolExecutionContext {
            host: &host_one,
            code_backend: None,
            approval_policy: ApprovalPolicy::AskEveryMutation,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &turn1_cancel,
            progress_sink: None,
        };
        assert!(
            orch_sess
                .execute_single(&call_write("s1"), &router, &ctx_t1, &prompter_sess)
                .result
                .ok
        );
        assert_eq!(prompter_sess.prompt_count(), 1);

        // New turn (fresh CancelToken) with remembered SheetOperation rule:
        // Call s2 (49 cells) auto-approved via SheetOperation; Call s3 (49 cells on turn 3) MUST prompt!
        let turn2_cancel = CancelToken::new();
        let ctx_t2 = ToolExecutionContext {
            host: &host,
            cancel: &turn2_cancel,
            ..ctx_t1
        };
        assert!(
            orch_sess
                .execute_single(&call_write("s2"), &router, &ctx_t2, &prompter_sess)
                .result
                .ok
        );
        assert_eq!(prompter_sess.prompt_count(), 1);

        let turn3_cancel = CancelToken::new();
        let ctx_t3 = ToolExecutionContext {
            host: &host,
            cancel: &turn3_cancel,
            ..ctx_t1
        };
        assert!(
            orch_sess
                .execute_single(&call_write("s3"), &router, &ctx_t3, &prompter_sess)
                .result
                .ok
        );
        assert_eq!(
            prompter_sess.prompt_count(),
            2,
            "49+49 across turns under SheetOperation must escalate and prompt"
        );
        assert_eq!(
            prompter_sess.requests.lock().unwrap()[1].risk,
            RiskLevel::BulkOrStructural
        );

        // 3. Clearing existing non-blank cells via set_cells(value: null) OR set_cells(value: "")
        //    escalates to DestructiveOrExternal with no session-rule auto-grant!
        let prompter_clear = RecordingPrompter::new(vec![
            ApprovalDecision::Approve,
            ApprovalDecision::Approve,
        ]);
        let clear_inv = ToolInvocation {
            turn_id: 1,
            call_id: "clr1".to_owned(),
            name: "set_cells".to_owned(),
            arguments: json!({ "edits": [{ "cell": "A1", "value": null }] }),
        };
        let clear_empty_str_inv = ToolInvocation {
            turn_id: 1,
            call_id: "clr_empty_str".to_owned(),
            name: "set_cells".to_owned(),
            arguments: json!({ "edits": [{ "cell": "A1", "value": "" }] }),
        };
        let fresh_cancel = CancelToken::new();
        let orch_clear = ToolOrchestrator::new();
        let ctx_clear_non_blank = ToolExecutionContext {
            host: &host_one,
            code_backend: None,
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &fresh_cancel,
            progress_sink: None,
        };
        let clr_res =
            orch_clear.execute_single(&clear_inv, &router, &ctx_clear_non_blank, &prompter_clear);
        assert!(clr_res.result.ok);
        assert_eq!(prompter_clear.prompt_count(), 1);
        assert_eq!(
            prompter_clear.requests.lock().unwrap()[0].risk,
            RiskLevel::DestructiveOrExternal
        );
        assert!(
            prompter_clear.requests.lock().unwrap()[0]
                .suggested_session_rule
                .is_none()
        );

        let clr_empty_str_res = orch_clear.execute_single(
            &clear_empty_str_inv,
            &router,
            &ctx_clear_non_blank,
            &prompter_clear,
        );
        assert!(clr_empty_str_res.result.ok);
        assert_eq!(
            prompter_clear.prompt_count(),
            2,
            "set_cells(value: \"\") on non-blank cell must prompt"
        );
        assert_eq!(
            prompter_clear.requests.lock().unwrap()[1].risk,
            RiskLevel::DestructiveOrExternal
        );
        assert!(
            prompter_clear.requests.lock().unwrap()[1]
                .suggested_session_rule
                .is_none()
        );

        // Clearing an ALREADY blank cell (overwritten_non_blank_cells == 0) via null or "" does NOT spuriously prompt.
        let blank_host = MockHost::new();
        let ctx_clear_blank = ToolExecutionContext {
            host: &blank_host,
            ..ctx_clear_non_blank
        };
        let clr_blank_res =
            orch_clear.execute_single(&clear_inv, &router, &ctx_clear_blank, &prompter_clear);
        assert!(clr_blank_res.result.ok);
        let clr_blank_str_res = orch_clear.execute_single(
            &clear_empty_str_inv,
            &router,
            &ctx_clear_blank,
            &prompter_clear,
        );
        assert!(clr_blank_str_res.result.ok);
        assert_eq!(prompter_clear.prompt_count(), 2);

        // 4. RunPythonTool cumulative 49 + 49 overwrite AND clearing non-blank cell prompt under OnRequest!
        struct ClearAndOverwriteBackend {
            overwritten: usize,
            cleared: usize,
        }
        impl CodeExecutionBackend for ClearAndOverwriteBackend {
            fn kind(&self) -> SandboxBackendKind {
                SandboxBackendKind::Monty
            }
            fn is_available(&self) -> bool {
                true
            }
            fn capabilities_summary(&self) -> String {
                "mock".to_owned()
            }
            fn preflight(&self, _code: &str) -> Result<(), String> {
                Ok(())
            }
            fn reset_session(&self) {}
            fn execute(
                &self,
                _req: CodeExecRequest,
                _host: &dyn WorkbookHostPort,
                _cancel: &CancelToken,
                _on_progress: &mut dyn FnMut(SandboxProgressEvent),
            ) -> Result<CodeExecOutcome, String> {
                Ok(CodeExecOutcome {
                    ok: true,
                    value: json!(null),
                    stdout: String::new(),
                    error: None,
                    error_code: None,
                    steering_hint: None,
                    elapsed_ms: 1,
                    host_elapsed_ms: 0,
                    session_reset: false,
                    staged_patch: Some(
                        StagedSandboxPatchBox::new(
                            vec!["py write".to_owned()],
                            false,
                            self.overwritten,
                            (),
                        )
                        .with_cleared_non_blank_cells(self.cleared),
                    ),
                    exported_files: Vec::new(),
                    slice_report: None,
                    extra_metadata: json!({}),
                })
            }
        }

        let py_backend_49 = ClearAndOverwriteBackend {
            overwritten: 49,
            cleared: 0,
        };
        let py_cancel = CancelToken::new();
        let orch_py = ToolOrchestrator::new();
        let prompter_py = RecordingPrompter::new(vec![
            ApprovalDecision::Approve,
            ApprovalDecision::Approve,
        ]);
        let ctx_py = ToolExecutionContext {
            host: &blank_host,
            code_backend: Some(&py_backend_49),
            approval_policy: ApprovalPolicy::OnRequest,
            confirm_blank_writes: true,
            mounts: &[],
            output_dir: None,
            cancel: &py_cancel,
            progress_sink: None,
        };
        let py_inv = |id: &str| ToolInvocation {
            turn_id: 1,
            call_id: id.to_owned(),
            name: "run_python".to_owned(),
            arguments: json!({ "code": "wb_set_cell(1, 1, 1)", "summary": "chunk write" }),
        };
        assert!(orch_py.execute_single(&py_inv("py1"), &router, &ctx_py, &prompter_py).result.ok);
        assert_eq!(prompter_py.prompt_count(), 0);
        assert!(orch_py.execute_single(&py_inv("py2"), &router, &ctx_py, &prompter_py).result.ok);
        assert_eq!(prompter_py.prompt_count(), 1);
        assert_eq!(
            prompter_py.requests.lock().unwrap()[0].risk,
            RiskLevel::BulkOrStructural
        );

        let py_backend_clear = ClearAndOverwriteBackend {
            overwritten: 1,
            cleared: 1,
        };
        let ctx_py_clear = ToolExecutionContext {
            code_backend: Some(&py_backend_clear),
            ..ctx_py
        };
        assert!(
            orch_py
                .execute_single(&py_inv("py3"), &router, &ctx_py_clear, &prompter_py)
                .result
                .ok
        );
        assert_eq!(prompter_py.prompt_count(), 2);
        assert_eq!(
            prompter_py.requests.lock().unwrap()[1].risk,
            RiskLevel::DestructiveOrExternal
        );
    }
}
