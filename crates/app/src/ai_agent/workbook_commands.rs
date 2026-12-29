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

fn structural_examples(
    wb: &sheetcore::Workbook,
    si: usize,
    op: &Structural,
) -> Vec<(u32, u32, String, String)> {
    let sheet = wb.sheet(si);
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
        .map(|(cell, _)| {
            let index = if row_axis { cell.row } else { cell.col };
            let from = if deleting {
                index
                    .checked_add(count)
                    .filter(|&i| i <= if row_axis { 1_048_575 } else { 16_383 })
            } else {
                index.checked_sub(count).filter(|&i| i >= at)
            };
            let before = wb
                .display_cell(si, cell.row, cell.col)
                .chars()
                .take(120)
                .collect::<String>();
            let after = match from {
                Some(i) => {
                    let (r, c) = if row_axis {
                        (i, cell.col)
                    } else {
                        (cell.row, i)
                    };
                    let value = wb.display_cell(si, r, c);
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

pub(super) fn rect_lock_conflict_error(
    app: &SheetApp,
    sheet: usize,
    rect: Region,
    include_sheet_name: bool,
) -> Result<(), String> {
    let norm = (
        rect.0.min(rect.2),
        rect.1.min(rect.3),
        rect.0.max(rect.2),
        rect.1.max(rect.3),
    );
    if let Some((holder_site, holder_name, r, c)) = app
        .net
        .as_ref()
        .and_then(|n| n.host_lock_conflict_rect(sheet, norm))
    {
        if holder_site == 0 {
            return Err(format!("{holder_name}，请稍后再试"));
        }
        return Err(if include_sheet_name {
            format!(
                "{} 正在编辑 {}!{}",
                holder_name,
                app.wb.sheet(sheet).name,
                crate::cell_name(r, c)
            )
        } else {
            format!("{} 正在编辑 {}", holder_name, crate::cell_name(r, c))
        });
    }
    if !app.doc.collab.locks.is_empty() {
        let site = app.net.as_ref().map_or(0, |n| n.site);
        if let Some(((r, c), holder)) = app.doc.collab.locks.conflicts_rect(
            sheet,
            norm.0,
            norm.1,
            norm.2,
            norm.3,
            site,
            app.lock_now(),
        ) {
            return Err(if include_sheet_name {
                format!(
                    "{} 正在编辑 {}!{}",
                    holder.name,
                    app.wb.sheet(sheet).name,
                    crate::cell_name(r, c)
                )
            } else {
                format!("{} 正在编辑 {}", holder.name, crate::cell_name(r, c))
            });
        }
    }
    Ok(())
}

fn command_target(app: &SheetApp, name: &str, args: &JsonValue) -> Result<(usize, Region), String> {
    let sheet_name = text(args, "sheet")?;
    let sheet = app
        .resolve_sheet_index(Some(sheet_name))
        .ok_or("未找到指定工作表")?;
    let rect = checked_ai_range(text(args, "range")?).ok_or("range 必须是有效的 A1 范围")?;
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
    rect_lock_conflict_error(app, sheet, rect, false)?;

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
                if name == "set_filter" && app.rect_overlaps_any_pivot(sheet, rect) {
                    return Err("不能在数据透视表区域设置筛选".into());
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
        let label = format!(
            "{}!{} · {after}",
            app.wb.sheet(self.sheet).name,
            range_label((r1, c1), (r2, c2))
        );
        let mut cells = if let Command::Structure(op) = &self.command {
            structural_examples(&app.wb, self.sheet, op)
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
            Command::Rule(rule) => {
                // Queued behind an earlier edit, the rule could wait forever: a rejected front
                // item stays until the user resolves it.
                if app.net.is_some()
                    && rule.uses_room_queue()
                    && !app.doc.collab.shift_intro.conditional_queue.is_empty()
                {
                    return Err("之前的协作编辑尚未确认，请先处理后再修改条件格式或数据验证".into());
                }
                let queued_before = app.last_forward_paste_tx();
                rule.apply(app, self.range)?;
                if let Some(tx_id) = app.last_forward_paste_tx()
                    && queued_before != Some(tx_id)
                {
                    return Ok(json!({
                        "pending_room_tx": tx_id,
                        "pending_conditional_paste": true,
                        "range": range_label((r1, c1), (r2, c2))
                    }));
                }
            }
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
        Ok(json!({"ok":true,"changed":!app.undo.ids_since(checkpoint).is_empty(),
            "range":range_label((r1,c1),(r2,c2))}))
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
    pub(crate) fn stage_ai_workbook_command(
        &self,
        call: &ToolCallSpec,
    ) -> Result<(String, AiPendingPreview), String> {
        Ok(Plan::build(self, &call.name, &call.arguments)?.preview(self))
    }

    /// Only a preflight / readback. A real edit still goes through the command port.
    pub(super) fn project_ai_axis_for_cell_preview(
        &self,
        call: &ToolCallSpec,
    ) -> Result<sheetcore::Workbook, String> {
        let plan = Plan::build(self, &call.name, &call.arguments)?;
        let Command::Structure(ref op) = plan.command else {
            return Err("无法预演此结构变化，请分步操作".into());
        };
        let mut copy = self.wb.clone();
        let intent = if self.net.is_some() {
            TxIntent::from_structural(plan.sheet, op)
        } else {
            TxIntent::from_structural_with_inserted_borders(plan.sheet, op)
        };
        let _ = WorkbookTx::execute(&mut copy, intent, (plan.sheet, 0, 0))
            .map_err(|err| err.message().to_owned())?;
        Ok(copy)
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
