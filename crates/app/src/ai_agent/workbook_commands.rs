//! Workbook-wide tools share a validated command plan between confirmation and execution.
use super::{
    AiPendingPreview, AiSelectionScope, JsonValue, SheetApp, ToolCallSpec, checked_ai_range,
    checked_ai_style_range, json, range_label,
};
use sheetcore::{
    cells::Shift,
    protection::ProtOp,
    structural::{CellShift, Structural},
    sync::{OutlineState, SheetMetaKind},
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
    Outline {
        label: String,
        before: Box<OutlineState>,
        after: Box<OutlineState>,
        affected: Region,
    },
    CellShift {
        op: CellShift,
        insert: bool,
        horizontal: bool,
    },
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
                    let formula = if sheet.formula_of(r, c).is_some()
                        && !wb.is_formula_hidden(si, r, c)
                    {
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

fn cell_shift_examples(
    wb: &sheetcore::Workbook,
    si: usize,
    rect: Region,
    count: u32,
    insert: bool,
    horizontal: bool,
) -> Vec<(u32, u32, String, String)> {
    let sheet = wb.sheet(si);
    let area = if horizontal {
        (rect.0, rect.1, rect.2, 16_383)
    } else {
        (rect.0, rect.1, 1_048_575, rect.3)
    };
    let limit = if horizontal { 16_383 } else { 1_048_575 };
    let start = if horizontal { rect.1 } else { rect.0 };
    sheet
        .iter_rect_views(area)
        .take(12)
        .map(|(cell, _)| {
            let index = if horizontal { cell.col } else { cell.row };
            let from = if !insert {
                index.checked_add(count).filter(|&i| i <= limit)
            } else {
                index.checked_sub(count).filter(|&i| i >= start)
            };
            let before = wb
                .display_cell(si, cell.row, cell.col)
                .chars()
                .take(120)
                .collect::<String>();
            let after = match from {
                Some(i) => {
                    let (r, c) = if horizontal {
                        (cell.row, i)
                    } else {
                        (i, cell.col)
                    };
                    let value = wb.display_cell(si, r, c);
                    let value = if value.is_empty() {
                        "空白".to_owned()
                    } else {
                        value.chars().take(120).collect()
                    };
                    let formula = if sheet.formula_of(r, c).is_some()
                        && !wb.is_formula_hidden(si, r, c)
                    {
                        "，公式引用将调整"
                    } else {
                        ""
                    };
                    format!("{value}（移自 {}{formula}）", crate::cell_name(r, c))
                }
                None if !insert => "空白（末端移出工作表）".into(),
                None => "新插入空单元格".into(),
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
    let allow_whole_axis = matches!(name, "set_conditional_format" | "set_validation")
        || (name == "edit_structure"
            && args
                .get("operation")
                .and_then(JsonValue::as_str)
                .is_some_and(|op| {
                    matches!(
                        op,
                        "group_rows"
                            | "ungroup_rows"
                            | "group_columns"
                            | "ungroup_columns"
                            | "insert_rows"
                            | "delete_rows"
                            | "insert_columns"
                            | "delete_columns"
                    )
                }));
    let rect = if allow_whole_axis {
        checked_ai_style_range(text(args, "range")?)
    } else {
        checked_ai_range(text(args, "range")?)
    }
    .ok_or("range 必须是有效的 A1 范围")?;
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
                let op_name = text(args, "operation")?;
                match op_name {
                    "insert_rows" | "delete_rows" | "insert_columns" | "delete_columns" => {
                        let (op, perm) = match op_name {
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
                            _ => unreachable!(),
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
                    "group_rows" | "ungroup_rows" | "group_columns" | "ungroup_columns" => {
                        if let Some(net) = app.net.as_ref()
                            && !net.supports_peer_eq_meta()
                        {
                            return Err(
                                "当前协作房间存在旧版客户端，暂不支持实时同步分级组合，请升级客户端后再试"
                                    .into(),
                            );
                        }
                        let before = app
                            .wb
                            .capture_outline_state(sheet)
                            .ok_or("未找到指定工作表")?;
                        let mut after = before.clone();
                        let (label, affected, perm) = match op_name {
                            "group_rows" => {
                                let count = u64::from(r2 - r1) + 1;
                                if count > 100_000 {
                                    return Err(
                                        "单次组合行数上限为 10 万行，请缩小选区范围".into(),
                                    );
                                }
                                let mut rows: std::collections::HashMap<u32, u8> =
                                    before.row_levels.iter().copied().collect();
                                for r in r1..=r2 {
                                    let next = rows
                                        .get(&r)
                                        .copied()
                                        .unwrap_or(0)
                                        .saturating_add(1)
                                        .min(7);
                                    rows.insert(r, next);
                                }
                                if rows.len() > 100_000 {
                                    return Err(
                                        "工作表分级行数上限为 10 万行，请缩小选区范围".into(),
                                    );
                                }
                                after.row_levels = rows.into_iter().collect();
                                after = after.canonical();
                                (
                                    format!("组合第 {}~{} 行", r1 + 1, r2 + 1),
                                    (r1, 0, r2, 16_383),
                                    ProtOp::FormatRows,
                                )
                            }
                            "ungroup_rows" => {
                                after.row_levels.retain_mut(|(r, lv)| {
                                    if *r >= r1 && *r <= r2 {
                                        if *lv <= 1 {
                                            return false;
                                        }
                                        *lv -= 1;
                                    }
                                    true
                                });
                                (
                                    format!("取消组合第 {}~{} 行", r1 + 1, r2 + 1),
                                    (r1, 0, r2, 16_383),
                                    ProtOp::FormatRows,
                                )
                            }
                            "group_columns" => {
                                let mut cols: std::collections::HashMap<u32, u8> =
                                    before.col_levels.iter().copied().collect();
                                for c in c1..=c2 {
                                    let next = cols
                                        .get(&c)
                                        .copied()
                                        .unwrap_or(0)
                                        .saturating_add(1)
                                        .min(7);
                                    cols.insert(c, next);
                                }
                                after.col_levels = cols.into_iter().collect();
                                after = after.canonical();
                                (
                                    format!(
                                        "组合 {}~{} 列",
                                        sheetcore::model::col_label(c1),
                                        sheetcore::model::col_label(c2)
                                    ),
                                    (0, c1, 1_048_575, c2),
                                    ProtOp::FormatColumns,
                                )
                            }
                            "ungroup_columns" => {
                                after.col_levels.retain_mut(|(c, lv)| {
                                    if *c >= c1 && *c <= c2 {
                                        if *lv <= 1 {
                                            return false;
                                        }
                                        *lv -= 1;
                                    }
                                    true
                                });
                                (
                                    format!(
                                        "取消组合 {}~{} 列",
                                        sheetcore::model::col_label(c1),
                                        sheetcore::model::col_label(c2)
                                    ),
                                    (0, c1, 1_048_575, c2),
                                    ProtOp::FormatColumns,
                                )
                            }
                            _ => unreachable!(),
                        };
                        app.wb
                            .sheet_meta_admission(
                                sheet,
                                &SheetMetaKind::Outline {
                                    before: Box::new(before.clone()),
                                    after: Box::new(after.clone()),
                                },
                            )
                            .map_err(str::to_owned)?;
                        (
                            Command::Outline {
                                label,
                                before: Box::new(before),
                                after: Box::new(after),
                                affected,
                            },
                            perm,
                        )
                    }
                    "shift_cells_right"
                    | "shift_cells_down"
                    | "shift_cells_left"
                    | "shift_cells_up" => {
                        if c1 == 0 && c2 >= 16_383 {
                            return Err(
                                "整行范围请使用 insert_rows / delete_rows，而非局部单元格位移"
                                    .into(),
                            );
                        }
                        if r1 == 0 && r2 >= 1_048_575 {
                            return Err(
                                "整列范围请使用 insert_columns / delete_columns，而非局部单元格位移"
                                    .into(),
                            );
                        }
                        if app.net.is_some() || app.doc.collab.room_lost {
                            return Err(
                                "实时协作模式下暂不支持 AI 局部单元格位移，请改用整行/整列插删或退出协作后重试"
                                    .into(),
                            );
                        }
                        let (insert, horizontal, perm) = match op_name {
                            "shift_cells_right" => (true, true, ProtOp::InsertColumns),
                            "shift_cells_down" => (true, false, ProtOp::InsertRows),
                            "shift_cells_left" => (false, true, ProtOp::DeleteColumns),
                            "shift_cells_up" => (false, false, ProtOp::DeleteRows),
                            _ => unreachable!(),
                        };
                        let direction = if horizontal {
                            Shift::Horizontal
                        } else {
                            Shift::Vertical
                        };
                        let op = CellShift::new(rect, direction, insert);
                        crate::doc_io::xls_bounds_guard::check_cell_shift_bounds(
                            &app.wb, sheet, &op,
                        )?;
                        WorkbookTx::preflight(&app.wb, &TxIntent::from_cell_shift(sheet, &op))
                            .map_err(|e| e.message().to_owned())?;
                        let ray = if horizontal {
                            (r1, c1, r2, 16_383)
                        } else {
                            (r1, c1, 1_048_575, c2)
                        };
                        let distance = if insert { op.count() } else { 0 };
                        let limit = if horizontal { 16_383 } else { 1_048_575 };
                        let mut last = if horizontal { c2 } else { r2 };
                        let mut include = |r: u32, c: u32| {
                            if (ray.0..=ray.2).contains(&r) && (ray.1..=ray.3).contains(&c) {
                                last = last.max(
                                    (if horizontal { c } else { r })
                                        .saturating_add(distance)
                                        .min(limit),
                                );
                            }
                        };
                        for (pos, _) in sh.iter_rect_views(ray) {
                            include(pos.row, pos.col);
                        }
                        for (pos, _) in sh.styles.iter_rect(ray) {
                            include(pos.row, pos.col);
                        }
                        for pos in sh.notes.keys().chain(sh.threads.keys()) {
                            include(pos.row, pos.col);
                        }
                        for &(r, c) in sh
                            .rich
                            .keys()
                            .chain(sh.hyperlinks.keys())
                            .chain(sh.ignored_errors.iter())
                        {
                            include(r, c);
                        }
                        for sp in &sh.sparklines {
                            include(sp.r, sp.c);
                        }
                        for &(top, left, bottom, right) in &sh.merges {
                            if (horizontal && r1 <= top && bottom <= r2 && left >= c1)
                                || (!horizontal && c1 <= left && right <= c2 && top >= r1)
                            {
                                include(bottom, right);
                            }
                        }
                        let ray_extent = if horizontal {
                            (r1, c1, r2, last)
                        } else {
                            (r1, c1, last, c2)
                        };
                        let area = u64::from(ray_extent.2 - ray_extent.0 + 1)
                            * u64::from(ray_extent.3 - ray_extent.1 + 1);
                        if area > 200_000 {
                            return Err(
                                "插入/删除单元格影响范围过大，请改用整行或整列插入/删除".into(),
                            );
                        }
                        rect_lock_conflict_error(app, sheet, ray_extent, false)?;
                        if sh
                            .protection
                            .as_ref()
                            .is_some_and(|p| p.sheet && app.local_has_any_locked(sh, ray_extent))
                        {
                            return Err("工作表保护禁止修改受影响的锁定单元格".into());
                        }
                        for (fr, fc) in op.affected_formula_positions(sh, &sh.name) {
                            rect_lock_conflict_error(app, sheet, (fr, fc, fr, fc), false)?;
                            if sh.protection.as_ref().is_some_and(|p| {
                                p.sheet && app.local_has_any_locked(sh, (fr, fc, fr, fc))
                            }) {
                                return Err("工作表保护禁止改写受影响的锁定公式单元格".into());
                            }
                        }
                        (
                            Command::CellShift {
                                op,
                                insert,
                                horizontal,
                            },
                            perm,
                        )
                    }
                    _ => return Err("未知的插删操作".into()),
                }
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
                if name == "set_validation"
                    && args.get("kind").and_then(JsonValue::as_str) == Some("cascade")
                    && (app.net.is_some() || app.doc.collab.room_lost)
                {
                    return Err(
                        "多级联动向导暂不支持在实时协作房间内应用，请退出协作后重试".into(),
                    );
                }
                if name == "set_filter" && app.rect_overlaps_any_pivot(sheet, rect) {
                    return Err("不能在数据透视表区域设置筛选".into());
                }
                let perm = if name == "set_filter" {
                    ProtOp::AutoFilter
                } else {
                    ProtOp::FormatCells
                };
                (
                    Command::Rule(rules::plan(&app.wb, sheet, name, rect, args)?),
                    perm,
                )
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
        let (preview_sheet, affected, before, after) = match &self.command {
            Command::Object(obj) => {
                let (b, a) = obj.summary();
                let (ps, rect) = obj.preview_target(self.sheet, self.range);
                (ps, rect, b, a)
            }
            Command::Rule(rule) => {
                let (b, a) = rule.summary(app.wb.sheet(self.sheet), self.range);
                (self.sheet, self.range, b, a)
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
                (self.sheet, rect, affected.to_string(), after)
            }
            Command::Outline {
                label, affected, ..
            } => (
                self.sheet,
                *affected,
                "工作表分级大纲".to_owned(),
                label.clone(),
            ),
            Command::CellShift {
                insert, horizontal, ..
            } => {
                let rect = if *horizontal {
                    (r1, c1, r2, 16_383)
                } else {
                    (r1, c1, 1_048_575, c2)
                };
                let mut after = match (*insert, *horizontal) {
                    (true, true) => "插入单元格（右侧右移）",
                    (true, false) => "插入单元格（下方下移）",
                    (false, true) => "删除单元格（右侧左移）",
                    (false, false) => "删除单元格（下方上移）",
                }
                .to_owned();
                if native_consent_needed(app) {
                    after.push_str("。厂商附件和 VBA 中写死的地址会保留原值");
                }
                (self.sheet, rect, "局部位移区域及其引用".to_owned(), after)
            }
        };
        let label = format!(
            "{}!{} · {after}",
            app.wb.sheet(self.sheet).name,
            range_label((r1, c1), (r2, c2))
        );
        let mut cells = match &self.command {
            Command::Structure(op) => structural_examples(&app.wb, self.sheet, op),
            Command::CellShift {
                op,
                insert,
                horizontal,
            } => cell_shift_examples(
                &app.wb,
                self.sheet,
                self.range,
                op.count(),
                *insert,
                *horizontal,
            ),
            _ => Vec::new(),
        };
        if cells.is_empty() {
            cells.push((affected.0, affected.1, before, after));
        }
        (
            label,
            AiPendingPreview {
                sheet_idx: preview_sheet,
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
            Command::Outline {
                label,
                before,
                after,
                ..
            } => {
                let changed = app.commit_peer_eq_meta(
                    self.sheet,
                    label,
                    SheetMetaKind::Outline { before, after },
                )?;
                return Ok(json!({
                    "ok": true,
                    "changed": changed,
                    "range": range_label((r1, c1), (r2, c2))
                }));
            }
            Command::CellShift {
                insert, horizontal, ..
            } => {
                if native_consent_needed(app) {
                    return Err("请先确认原生文件私有部件的结构编辑提示".into());
                }
                app.shift_cells(insert, horizontal);
                if app.undo.ids_since(checkpoint).is_empty()
                    && app.status != "所选方向没有需要移动的内容或引用"
                {
                    return Err(if app.status.is_empty() {
                        "单元格位移未应用".into()
                    } else {
                        app.status.clone()
                    });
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

    /// Existing content a rule would replace outside the range it names, such as
    /// the helper list of a linked dropdown.
    pub(super) fn ai_rule_overwrites(
        &self,
        call: &ToolCallSpec,
    ) -> Result<Option<(usize, AiPendingPreview)>, String> {
        let plan = Plan::build(self, &call.name, &call.arguments)?;
        Ok(match &plan.command {
            Command::Rule(rule) => rule.helper_overwrites(&self.wb),
            _ => None,
        })
    }

    /// Only a preflight / readback. A real edit still goes through the command port.
    pub(super) fn project_ai_axis_for_cell_preview(
        &self,
        call: &ToolCallSpec,
    ) -> Result<sheetcore::Workbook, String> {
        let plan = Plan::build(self, &call.name, &call.arguments)?;
        let intent = match &plan.command {
            Command::Structure(op) => {
                if self.net.is_some() {
                    TxIntent::from_structural(plan.sheet, op)
                } else {
                    TxIntent::from_structural_with_inserted_borders(plan.sheet, op)
                }
            }
            Command::CellShift { op, .. } => TxIntent::from_cell_shift(plan.sheet, op),
            Command::Outline { .. } => return Ok(self.wb.clone()),
            _ => return Err("无法预演此结构变化，请分步操作".into()),
        };
        let mut copy = self.wb.clone();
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
