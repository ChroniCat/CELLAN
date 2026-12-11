//! Workbook-wide tools share a validated command plan between confirmation and execution.
use super::{
    AiPendingPreview, AiSelectionScope, JsonValue, SheetApp, ToolCallSpec, checked_ai_range, json,
    range_label,
};
use sheetcore::{
    protection::ProtOp,
    structural::Structural,
    tx::{TxIntent, WorkbookTx},
};

mod analysis_objects;
mod rules;
#[cfg(test)]
mod tests;

pub(super) const TOOLS: &[&str] = &[
    "manage_chart",
    "manage_pivot",
    "set_filter",
    "set_conditional_format",
    "set_validation",
    "edit_structure",
];
type Region = (u32, u32, u32, u32);

/// One structural request may be outstanding per collaboration session. The UI
/// records the undo ticket at the moment it applies the host's accepted echo.
#[derive(Clone, Debug)]
pub(super) struct StructureReceipt {
    document: u64,
    sheet_id: u64,
    site: u32,
    room: String,
    operation: Structural,
    result: std::sync::Arc<std::sync::OnceLock<Result<Option<u64>, String>>>,
}

impl StructureReceipt {
    pub(super) fn poll(&mut self, app: &SheetApp) -> Option<Result<Option<u64>, String>> {
        if let Some(done) = self.result.get() {
            return Some(done.clone());
        }
        if app.doc_uid != self.document
            || app.doc.collab.room_lost
            || app.doc.collab.in_snapshot
            || !app
                .net
                .as_ref()
                .is_some_and(|n| n.site == self.site && n.session_id == self.room)
        {
            return Some(Err("协作会话已变化，无法确认该结构操作".into()));
        }
        None
    }
}

fn definition(name: &str, description: &str, extra: JsonValue, required: &[&str]) -> JsonValue {
    let mut props = json!({
        "sheet":{"type":"string","description":"工作表名称"},
        "range":{"type":"string","description":"包含两端的 A1 地址范围，如 B2:F200"}
    });
    for (k, v) in extra.as_object().expect("tool properties").iter() {
        props[k] = v.clone();
    }
    let fields: Vec<_> = ["sheet", "range"]
        .into_iter()
        .chain(required.iter().copied())
        .collect();
    json!({"type":"function","function":{"name":name,"description":description,"parameters":{
        "type":"object","properties":props,"required":fields,"additionalProperties":false
    }}})
}

pub(super) fn definitions() -> Vec<JsonValue> {
    let mut out = analysis_objects::definitions();
    out.extend(rules::definitions());
    out.push(definition("edit_structure", "插入或删除整行/整列。用范围的行或列跨度确定数量，如 B3:B4 指第 3、4 行。公式及引用随之调整。", json!({
        "operation":{"type":"string","enum":["insert_rows","delete_rows","insert_columns","delete_columns"]}
    }), &["operation"]));
    out
}

fn text<'a>(args: &'a JsonValue, field: &str) -> Result<&'a str, String> {
    args.get(field)
        .and_then(JsonValue::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("缺少或无效的 {field}"))
}

enum Command {
    Object(analysis_objects::ObjectPlan),
    Rule(rules::RulePlan),
    Structure(Structural),
}

struct Plan {
    sheet: usize,
    range: Region,
    command: Command,
}

fn native_consent_needed(app: &SheetApp) -> bool {
    app.tasks.private_part_edit_consent != Some(app.doc_uid)
        && app
            .wb
            .office_source
            .as_ref()
            .is_some_and(|s| s.has_private_parts())
}

fn host_metadata_scope(app: &SheetApp, command: &Command) -> Option<&'static str> {
    (app.net.as_ref().is_some_and(|n| n.hosting)
        && !matches!(command, Command::Structure(_))
        && !matches!(command, Command::Rule(r) if r.is_synced_filter()))
        .then_some("此工作簿元数据保存在主持人文档中。在线访客看到的网格可能只包含部分结果；完整规则和对象以主持人保存的文件为准。")
}

fn structural_examples(
    sheet: &sheetcore::Sheet,
    op: &Structural,
) -> Vec<(u32, u32, String, String)> {
    let (row_axis, deleting, at, count) = match *op {
        Structural::InsertRows { at, n } => (true, false, at, n),
        Structural::DeleteRows { at, n } => (true, true, at, n),
        Structural::InsertCols { at, n } => (false, false, at, n),
        Structural::DeleteCols { at, n } => (false, true, at, n),
    };
    let area = if row_axis {
        (at, 0, 1_048_575, 16_383)
    } else {
        (0, at, 1_048_575, 16_383)
    };
    sheet
        .iter_rect_views(area)
        .take(12)
        .map(|(cell, data)| {
            let index = if row_axis { cell.row } else { cell.col };
            let from = if deleting {
                index
                    .checked_add(count)
                    .filter(|&i| i <= if row_axis { 1_048_575 } else { 16_383 })
            } else {
                index.checked_sub(count).filter(|&i| i >= at)
            };
            let before: String = data.value().display().chars().take(120).collect();
            let after = match from {
                Some(i) => {
                    let (r, c) = if row_axis {
                        (i, cell.col)
                    } else {
                        (cell.row, i)
                    };
                    let value = sheet.value(r, c).display();
                    let value = if value.is_empty() {
                        "空白".to_owned()
                    } else {
                        value.chars().take(120).collect()
                    };
                    let formula = if sheet.formula_of(r, c).is_some() {
                        "，公式引用将调整"
                    } else {
                        ""
                    };
                    format!("{value}（移自 {}{formula}）", crate::cell_name(r, c))
                }
                None if deleting => "空白（末端移出工作表）".into(),
                None => "新插入位置（表格计算列按原规则填充）".into(),
            };
            (cell.row, cell.col, before, after)
        })
        .collect()
}

fn command_target(app: &SheetApp, name: &str, args: &JsonValue) -> Result<(usize, Region), String> {
    let sheet_name = text(args, "sheet")?;
    let sheet = app
        .resolve_sheet_index(Some(sheet_name))
        .ok_or("未找到指定工作表")?;
    let rect = checked_ai_range(text(args, "range")?).ok_or("range 必须是有效的 A1 范围")?;
    let (r1, c1, r2, c2) = rect;
    if app.editing.is_some() || app.editor.dv_alert.is_some() {
        return Err("请先完成当前单元格输入，再更改工作簿结构或规则".into());
    }
    let waiting_sync = if name == "manage_pivot" {
        app.is_collab_guest() && !app.doc.collab.joined_doc && !app.doc.collab.room_lost
    } else {
        app.is_collab_guest() && (!app.doc.collab.joined_doc || app.doc.collab.room_lost)
    };
    if app.doc.calc.deps_pending
        || app.doc.collab.in_snapshot
        || waiting_sync
        || app
            .net
            .as_ref()
            .is_some_and(crate::net::Net::pending_structure)
    {
        return Err("工作簿仍在构建依赖或等待协作同步，请稍后重试".into());
    }
    if !matches!(
        name,
        "edit_structure" | "manage_pivot" | "manage_chart" | "set_filter"
    ) && app.is_collab_guest()
    {
        return Err("该工作簿元数据操作需由协作主持人执行".into());
    }
    let site = app.net.as_ref().map_or(0, |n| n.site);
    if let Some(((.., r, c), h)) = app.doc.collab.locks.iter().find(|((s, r, c), h)| {
        *s == sheet && h.site != site && (r1..=r2).contains(r) && (c1..=c2).contains(c)
    }) {
        return Err(format!("{} 正在编辑 {}", h.name, crate::cell_name(r, c)));
    }

    Ok((sheet, rect))
}

mod object_preparation;
pub(super) use object_preparation::{PreparedObject, prepare_ai_object};

impl Plan {
    fn build(app: &SheetApp, name: &str, args: &JsonValue) -> Result<Self, String> {
        let (sheet, rect) = command_target(app, name, args)?;
        let (r1, c1, r2, c2) = rect;
        let sh = app.wb.sheet(sheet);
        let (command, permission) = match name {
            "edit_structure" => {
                let (op, perm) = match text(args, "operation")? {
                    "insert_rows" => (
                        Structural::InsertRows {
                            at: r1,
                            n: r2 - r1 + 1,
                        },
                        ProtOp::InsertRows,
                    ),
                    "delete_rows" => (
                        Structural::DeleteRows {
                            at: r1,
                            n: r2 - r1 + 1,
                        },
                        ProtOp::DeleteRows,
                    ),
                    "insert_columns" => (
                        Structural::InsertCols {
                            at: c1,
                            n: c2 - c1 + 1,
                        },
                        ProtOp::InsertColumns,
                    ),
                    "delete_columns" => (
                        Structural::DeleteCols {
                            at: c1,
                            n: c2 - c1 + 1,
                        },
                        ProtOp::DeleteColumns,
                    ),
                    _ => return Err("未知的插删操作".into()),
                };
                WorkbookTx::preflight(&app.wb, &TxIntent::from_structural(sheet, &op))
                    .map_err(|e| e.message().to_owned())?;
                if let Some((holder, r, c)) = app.structural_lease_conflict(sheet, &op) {
                    return Err(format!(
                        "{holder} 正在编辑受影响的 {}",
                        crate::cell_name(r, c)
                    ));
                }
                (Command::Structure(op), perm)
            }
            "manage_chart" | "manage_pivot" => {
                let perm = if name == "manage_chart" {
                    ProtOp::EditObjects
                } else {
                    ProtOp::PivotTables
                };
                (
                    Command::Object(analysis_objects::plan(app, name, sheet, rect, args)?),
                    perm,
                )
            }
            "set_filter" | "set_conditional_format" | "set_validation" => {
                if name == "set_validation" && sh.protection.as_ref().is_some_and(|p| p.sheet) {
                    return Err("受保护工作表无法更改数据验证".into());
                }
                let perm = if name == "set_filter" {
                    ProtOp::AutoFilter
                } else {
                    ProtOp::FormatCells
                };
                (Command::Rule(rules::plan(sh, name, rect, args)?), perm)
            }
            _ => return Err("未知的工作簿工具".into()),
        };
        if sh.protection.as_ref().is_some_and(|p| !p.can(permission)) {
            return Err("工作表保护禁止该操作".into());
        }
        Ok(Self {
            sheet,
            range: rect,
            command,
        })
    }

    fn preview(&self, app: &SheetApp) -> (String, AiPendingPreview) {
        let (r1, c1, r2, c2) = self.range;
        let (affected, before, after) = match &self.command {
            Command::Object(obj) => {
                let (b, a) = obj.summary();
                (obj.affected(self.range), b, a)
            }
            Command::Rule(rule) => {
                let (b, a) = rule.summary(app.wb.sheet(self.sheet), self.range);
                (self.range, b, a)
            }
            Command::Structure(op) => {
                let (rect, affected) = match op {
                    Structural::InsertRows { .. } | Structural::DeleteRows { .. } => {
                        ((r1, 0, r2, 16_383), "整行及其引用")
                    }
                    Structural::InsertCols { .. } | Structural::DeleteCols { .. } => {
                        ((0, c1, 1_048_575, c2), "整列及其引用")
                    }
                };
                let mut after = op.label();
                if native_consent_needed(app) {
                    after.push_str("。厂商附件和 VBA 中写死的地址会保留原值");
                }
                (rect, affected.to_string(), after)
            }
        };
        let mut label = format!(
            "{}!{} · {after}",
            app.wb.sheet(self.sheet).name,
            range_label((r1, c1), (r2, c2))
        );
        if let Some(scope) = host_metadata_scope(app, &self.command) {
            label.push_str("。");
            label.push_str(scope);
        }
        let mut cells = if let Command::Structure(op) = &self.command {
            structural_examples(app.wb.sheet(self.sheet), op)
        } else {
            Vec::new()
        };
        if cells.is_empty() {
            cells.push((affected.0, affected.1, before, after));
        }
        (
            label,
            AiPendingPreview {
                sheet_idx: self.sheet,
                rects: vec![affected],
                cells,
            },
        )
    }

    fn apply(self, app: &mut SheetApp) -> Result<JsonValue, String> {
        let (r1, c1, r2, c2) = self.range;
        let scoped = AiSelectionScope::enter(app, self.sheet, r1, c1, r2, c2);
        let app = &mut *scoped.app;
        let checkpoint = app.undo.checkpoint();
        let scope = host_metadata_scope(app, &self.command);
        app.ai.pending_canvas_room_tx = None;
        match self.command {
            Command::Object(obj) => {
                obj.apply(app)?;
                if let Some(tx_id) = app.ai.pending_canvas_room_tx.take() {
                    return Ok(json!({
                        "pending_room_tx": tx_id,
                        "pending_canvas_objects": true,
                        "range": range_label((r1, c1), (r2, c2))
                    }));
                }
            }
            Command::Rule(rule) => rule.apply(app, self.range)?,
            Command::Structure(op) => {
                if native_consent_needed(app) {
                    return Err("请先确认原生文件私有部件的结构编辑提示".into());
                }
                let desc = op.label();
                app.structural(op.clone());
                if app
                    .net
                    .as_ref()
                    .is_some_and(crate::net::Net::pending_structure)
                {
                    let net = app.net.as_ref().unwrap();
                    app.ai.structure_receipt = Some(StructureReceipt {
                        document: app.doc_uid,
                        sheet_id: app.wb.sheet(self.sheet).identity,
                        room: net.session_id.clone(),
                        site: net.site,
                        operation: op,
                        result: Default::default(),
                    });
                    return Ok(json!({"ok":true,"pending_structure":true,"op":desc,
                        "sheet_id":app.wb.sheet(self.sheet).identity,"range":range_label((r1,c1),(r2,c2))}));
                }
                if app.undo.ids_since(checkpoint).is_empty() {
                    return Err(app.status.clone());
                }
            }
        }
        let mut result = json!({"ok":true,"changed":!app.undo.ids_since(checkpoint).is_empty(),
            "range":range_label((r1,c1),(r2,c2))});
        if let Some(scope) = scope {
            result["collaboration"] = json!(scope);
        }
        Ok(result)
    }
}

impl SheetApp {
    pub(crate) fn ai_structural_reply(
        &self,
        applied: Option<(usize, &Structural, Option<u64>)>,
        err: Option<&str>,
    ) {
        let Some(receipt) = &self.ai.structure_receipt else {
            return;
        };
        if self.doc_uid != receipt.document
            || !self
                .net
                .as_ref()
                .is_some_and(|n| n.site == receipt.site && n.session_id == receipt.room)
        {
            return;
        }
        let result = match applied {
            Some((sheet, op, undo))
                if self
                    .wb
                    .sheets
                    .get(sheet)
                    .is_some_and(|s| s.identity == receipt.sheet_id)
                    && *op == receipt.operation
                    && undo.is_some() =>
            {
                Ok(undo)
            }
            Some(_) => Err("主持人回执与预览的结构操作不一致，未关联本轮撤销".into()),
            None => Err(err.unwrap_or("结构操作未应用").into()),
        };
        let _ = receipt.result.set(result);
    }
    pub(super) fn stage_ai_workbook_command(
        &self,
        call: &ToolCallSpec,
    ) -> Result<(String, AiPendingPreview), String> {
        Ok(Plan::build(self, &call.name, &call.arguments)?.preview(self))
    }

    pub(super) fn ai_edit_structure_needs_native_consent(&self) -> bool {
        native_consent_needed(self)
    }

    pub(super) fn approve_ai_native_structure(&mut self, call: &ToolCallSpec) {
        if call.name == "edit_structure" && native_consent_needed(self) {
            self.tasks.private_part_edit_consent = Some(self.doc_uid);
        }
    }

    pub(crate) fn ai_workbook_command(
        &mut self,
        name: &str,
        args: &JsonValue,
    ) -> (String, JsonValue) {
        match Plan::build(self, name, args).and_then(|plan| plan.apply(self)) {
            Ok(result) => (
                if result["pending_structure"] == true || result.get("pending_room_tx").is_some() {
                    "正在等待主持人确认".into()
                } else {
                    format!("已处理 {name}")
                },
                result,
            ),
            Err(error) => (error.clone(), json!({"ok":false,"error":error})),
        }
    }
}
