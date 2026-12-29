//! 假设分析与公式/宏辅助弹窗（零 `SheetApp` 耦合）：
//! - 单变量求解引擎与弹窗 (`cell_num`, `poke_cell`, `goal_seek_run`, `goal_window`)
//! - 方案管理器、切换与方案摘要表 (`scenario_window`, `show_scenario`, `parse_rect`, `build_scenario_summary`)
//! - 动态模拟运算表引擎与弹窗 (`data_table_run`, `dtable_window`)
//! - 公式求值入口、跨表追踪弹窗、名称管理器、监视窗口 (`open_evaluate_formula`, `draw_cross_trace_popup`, `name_manager_window`, `watch_window`)
//! - 跨表取数弹窗与 VBA 宏运行/只读查看弹窗 (`link_dialog`, `macro_run_dialog`, `open_macro_view`, `macro_window`)

use crate::app_state::{FormulaDialogsState, WhatIfDialogsState};
use crate::doc_session::{DocAnalysisState, DocCalcState, DocViewState};
use crate::{parse_a1_ref, theme, ui_kit, EvalFormulaDlg};
use eframe::egui;
use sheetcore::model::{cell_name, Cell, Value, Workbook};
use std::path::Path;
use std::sync::Arc;

/// 短生命周期窄状态视图（保留 `wb` 与 `undo` 原始字段名，与 M1 裸写棘轮 1:1 对齐）。
pub(crate) struct WhatIfFormulaCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) undo: &'a mut sheetcore::undo::UndoStack,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) doc_uid: u64,
    pub(crate) wb_epoch: u64,
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) status: &'a mut String,
    pub(crate) calc: &'a mut DocCalcState,
    pub(crate) view: &'a mut DocViewState,
    pub(crate) analysis: &'a mut DocAnalysisState,
    pub(crate) formula_dlg: &'a mut FormulaDialogsState,
    pub(crate) what_if: &'a mut WhatIfDialogsState,
    pub(crate) has_net: bool,
    pub(crate) room_lost: bool,
}

/// 假设分析与公式弹窗窄接口宿主（所有写后/重算/协同钩子均在释放 `ctx_mut()` 后调用）。
pub(crate) trait WhatIfFormulaHost {
    fn ctx_mut(&mut self) -> WhatIfFormulaCtx<'_>;
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn cell_in_any_pivot(&self, sheet: usize, r: u32, c: u32) -> bool;
    fn is_editing(&self) -> bool;
    fn commit_edit(&mut self);
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool;
    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], label: &str) -> bool;
    fn write_preflight_op(
        &mut self,
        keys: &[(u32, u32)],
        label: &str,
        op: sheetcore::protection::ProtOp,
    ) -> bool;
    fn commit_goal_seek_value(
        &mut self,
        sheet: usize,
        r: u32,
        c: u32,
        val: f64,
        label: &str,
    ) -> Result<bool, String>;
    fn rect_sel_blocked_on(&self, sheet: usize, a: (u32, u32), b: (u32, u32)) -> bool;
    fn apply_selection_span(&mut self, anchor: (u32, u32), target: (u32, u32)) -> bool;
    fn block_selection(&mut self);
    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta>;
    fn record_deltas(&mut self, label: &str, deltas: Vec<sheetcore::undo::CellDelta>);
    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]);
    fn recalc_all_and_deps_adaptive(&mut self);
    fn broadcast_cells(&mut self, keys: &[(usize, u32, u32)]);
    fn switch_sheet_view(&mut self, idx: usize) -> bool;
    fn ensure_visible(&mut self);
    fn valid_defined_name_and_refers(&self, name: &str, refers: &str) -> bool;
    fn submit_defined_name_intent(
        &mut self,
        intent: sheetcore::tx::DefinedNameIntent,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, sheetcore::tx::TxError>;
    fn can_change_sheets(&mut self) -> bool;
    fn append_sheet_tab(
        &mut self,
        sheet: sheetcore::model::Sheet,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, String>;
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String>;
    fn only_shared_cell_edits(&self) -> bool {
        false
    }
    fn preserve_shared_gen_after_doc_gen_bump(&mut self, _prev_gen: u64) {}
    fn sync_legacy_arrays_meta(
        &mut self,
        _sheet: usize,
        _before: Vec<(sheetcore::model::CellRef, (u32, u32, u32, u32))>,
        _was_shared_only: bool,
    ) {
    }
    fn apply_tx_effects(&mut self, label: &str, effects: &sheetcore::tx::TxEffects);
    fn fresh_deps_for_worker(&mut self) -> Option<Arc<sheetcore::formula::deps::Deps>>;
    fn execute_data_table_tx(
        &mut self,
        sheet: usize,
        out_rect: (u32, u32, u32, u32),
        cells: Vec<((u32, u32), Cell)>,
        label: &str,
    ) -> Result<bool, String>;
}

/// 解析 `"A1"` / `"$B$2"` 形式的单元格地址。
pub(crate) fn parse_addr(s: &str) -> Option<(u32, u32)> {
    parse_a1_ref(s.trim().trim_start_matches('$').replace('$', "").as_str())
}

/// `"A1:C3"` / `"A1"` → `(r1, c1, r2, c2)`。
pub(crate) fn parse_rect(s: &str) -> Option<(u32, u32, u32, u32)> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    if let Some(r) = sheetcore::table::parse_a1(t) {
        return Some(r);
    }
    parse_a1_ref(t).map(|(r, c)| (r, c, r, c))
}

// ============================================================================
// 1. 单变量求解（Goal Seek）
// ============================================================================

/// 单元格当前数值（数字才算，其它返回 `None`）。
pub(crate) fn cell_num(wb: &Workbook, sheet_idx: usize, r: u32, c: u32) -> Option<f64> {
    match wb.sheet(sheet_idx).get(r, c).map(|x| x.value.clone()) {
        Some(Value::Number(n)) => Some(n),
        _ => None,
    }
}

/// 把一个数字写进格子并按依赖图重算受影响的公式（不记撤销，求解器内部用）。
pub(crate) fn poke_cell(
    wb: &mut Workbook,
    sheet_idx: usize,
    deps: &sheetcore::formula::deps::Deps,
    r: u32,
    c: u32,
    v: f64,
) {
    let sh = wb.sheet_mut(sheet_idx);
    let mut cell = sh.get(r, c).map(|c| c.into_owned()).unwrap_or_default();
    cell.value = Value::Number(v);
    cell.formula = None;
    sh.set(r, c, cell);
    let keys = [(sheet_idx, r, c)];
    sheetcore::formula::recalc_dirty(wb, deps, &keys);
}

/// 在隔离工作簿克隆上运行单变量求解试算迭代，绝不修改正式工作簿，也不污染正式依赖图。
/// 成功时返回 `(changing_value, achieved_target_value)`。
pub(crate) fn goal_seek_solve_isolated(
    wb: &Workbook,
    deps: Option<&sheetcore::formula::deps::Deps>,
    si: usize,
    tr: u32,
    tc: u32,
    goal: f64,
    vr: u32,
    vc: u32,
) -> Result<(f64, f64), String> {
    let en = crate::i18n::is_en();
    let t = crate::i18n::pick;
    if si >= wb.sheets.len() {
        return Err(t("目标工作表无效", "Invalid worksheet").into());
    }
    let Some(orig) = cell_num(wb, si, vr, vc) else {
        return Err(t(
            "可变单元格必须包含数值",
            "Changing cell must contain a number",
        )
        .into());
    };
    let mut trial_wb = wb.clone_for_calc();
    let trial_deps = match deps {
        Some(d) => Arc::new(d.fork_isolated()),
        None => Arc::new(sheetcore::formula::deps::Deps::build(&trial_wb)),
    };
    let mut eval = |x: f64| -> Option<f64> {
        poke_cell(&mut trial_wb, si, &trial_deps, vr, vc, x);
        cell_num(&trial_wb, si, tr, tc).map(|v| v - goal)
    };
    let mut x0 = orig;
    let Some(mut f0) = eval(x0) else {
        return Err(t(
            "目标单元格不是数字（公式可能出错）",
            "Set cell is not a number (formula may contain an error)",
        )
        .into());
    };
    let solved = if f0.abs() < 1e-9 {
        Some(x0)
    } else {
        let step = if x0.abs() > 1e-9 { x0.abs() * 0.1 } else { 1.0 };
        let mut x1 = x0 + step;
        let Some(mut f1) = eval(x1) else {
            return Err(t("目标单元格不是数字", "Set cell is not a number").into());
        };
        let mut lo = f64::NAN;
        let mut hi = f64::NAN;
        let mut found = None;
        for _ in 0..60 {
            if f1.abs() < 1e-9 {
                found = Some(x1);
                break;
            }
            if f0.abs() < 1e-9 {
                found = Some(x0);
                break;
            }
            // 记下括住根的区间，割线法跳飞时用二分
            if f0 * f1 < 0.0 {
                lo = x0;
                hi = x1;
            }
            let denom = f1 - f0;
            let mut next = if denom.abs() > 1e-15 {
                x1 - f1 * (x1 - x0) / denom
            } else {
                f64::NAN
            };
            if !next.is_finite()
                || (lo.is_finite() && hi.is_finite() && (next < lo.min(hi) || next > lo.max(hi)))
            {
                next = if lo.is_finite() && hi.is_finite() {
                    (lo + hi) * 0.5
                } else {
                    x1 + step
                };
            }
            x0 = x1;
            f0 = f1;
            x1 = next;
            let Some(val) = eval(x1) else {
                return Err(t("目标单元格不是数字", "Set cell is not a number").into());
            };
            f1 = val;
            if (x1 - x0).abs() < 1e-12 * (1.0 + x1.abs()) {
                break;
            }
        }
        if found.is_some() {
            found
        } else if f1.abs() < 1e-6 {
            Some(x1)
        } else {
            return Err(if en {
                format!("No solution found (last residual {:.6})", f1)
            } else {
                format!("未找到可行解（末次偏差 {:.6}）", f1)
            });
        }
    };
    drop(eval);
    let sol = solved.unwrap_or(orig);
    poke_cell(&mut trial_wb, si, &trial_deps, vr, vc, sol);
    let achieved = cell_num(&trial_wb, si, tr, tc).unwrap_or(goal);
    Ok((sol, achieved))
}

/// 单变量求解：找可变格的值，让目标格的公式等于目标值。
/// 试算阶段在隔离工作簿克隆与隔离 `Deps::fork_isolated()` 上执行，绝不修改正式工作簿或污染 `INDIRECT`/`OFFSET` 动态追踪表；
/// 仅在通过保护/锁定预检且求解收敛后才用正式依赖图写回最终结果，失败或被拒时零副作用。
pub(crate) fn goal_seek_run<H: WhatIfFormulaHost>(
    host: &mut H,
    tr: u32,
    tc: u32,
    goal: f64,
    vr: u32,
    vc: u32,
) -> Result<f64, String> {
    let t = crate::i18n::pick;
    let si = *host.ctx_mut().sheet_idx;
    if host.cell_in_any_pivot(si, vr, vc) {
        return Err(t(
            "可变单元格位于数据透视表内，不能修改",
            "Changing cell is inside a PivotTable and cannot be modified",
        )
        .into());
    }
    if !host.write_preflight(&[(vr, vc)], t("单变量求解", "Goal Seek")) {
        let msg = host.ctx_mut().status.clone();
        return Err(if msg.is_empty() {
            t(
                "工作表受保护，无法修改可变单元格",
                "Worksheet is protected; changing cell cannot be modified",
            )
            .into()
        } else {
            msg
        });
    }
    let ctx = host.ctx_mut();
    let si = *ctx.sheet_idx;
    let deps_opt = ctx.calc.deps_built.then(|| ctx.calc.deps.as_ref());
    let (sol, _) = goal_seek_solve_isolated(ctx.wb, deps_opt, si, tr, tc, goal, vr, vc)?;
    let live_deps = if ctx.calc.deps_built {
        ctx.calc.deps.clone()
    } else {
        Arc::new(sheetcore::formula::deps::Deps::build(ctx.wb))
    };
    poke_cell(ctx.wb, si, &live_deps, vr, vc, sol);
    Ok(sol)
}

fn goal_basis(ctx: &WhatIfFormulaCtx<'_>, vr: u32, vc: u32) -> crate::doc_session::GoalSeekBasis {
    let si = *ctx.sheet_idx;
    crate::doc_session::GoalSeekBasis {
        doc_uid: ctx.doc_uid,
        wb_epoch: ctx.wb_epoch,
        doc_gen: *ctx.doc_gen,
        sheet_identity: ctx.wb.sheet(si).identity,
        si,
        vr,
        vc,
        parameters: ctx.what_if.goal_parameters().map(str::to_owned),
    }
}

pub(crate) fn goal_window<H: WhatIfFormulaHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, solve, accept_preview, revert_preview) = {
        let ctx = host.ctx_mut();
        if !ctx.what_if.goal_dlg {
            return;
        }
        let mut open = true;
        let mut solve = false;
        let mut accept_preview = false;
        let mut revert_preview = false;
        let has_preview = ctx.what_if.goal_preview.is_some();
        let bg_running = ctx.calc.bg_goal_seek_rx.is_some();
        let lbl_w = if en { 118.0_f32 } else { 84.0_f32 };
        ui_kit::window(
            egui_ctx,
            tr("单变量求解", "Goal Seek"),
            if en { 460.0_f32 } else { 430.0_f32 },
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_section_title(ui, tr("求解参数", "Goal Seek Parameters"));
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("目标单元格:", "Set cell:")),
                    );
                    let r = ui_kit::singleline_edit(ui, &mut ctx.what_if.goal_target, |te| {
                        te.desired_width(160.0)
                    });
                    ui_kit::autofocus(ui, &r);
                });
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("目标值:", "To value:")),
                    );
                    ui_kit::singleline_edit(ui, &mut ctx.what_if.goal_goal, |te| {
                        te.desired_width(160.0)
                    });
                });
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("可变单元格:", "By changing cell:")),
                    );
                    ui_kit::singleline_edit(ui, &mut ctx.what_if.goal_input, |te| {
                        te.desired_width(160.0)
                    });
                });
            });
            if !ctx.what_if.goal_msg.is_empty() {
                ui.add_space(8.0);
                ui_kit::state_banner(
                    ui,
                    if has_preview || bg_running {
                        ui_kit::StateKind::Info
                    } else {
                        ui_kit::StateKind::Warn
                    },
                    &ctx.what_if.goal_msg,
                    "",
                );
            }
            if has_preview {
                let (ok_c, cancel_c) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("接受结果", "Accept"),
                    true,
                    tr("还原原值", "Revert"),
                );
                if ok_c {
                    accept_preview = true;
                }
                if cancel_c {
                    revert_preview = true;
                }
            } else {
                let (ok_c, cancel_c) = ui_kit::footer_ok_cancel(
                    ui,
                    tr("求解", "Solve"),
                    !bg_running,
                    tr("取消", "Cancel"),
                );
                if ok_c {
                    solve = true;
                }
                if cancel_c {
                    ctx.calc.bg_goal_seek_rx = None;
                    ctx.what_if.goal_dlg = false;
                }
            }
        });
        (open, solve, accept_preview, revert_preview)
    };
    if accept_preview {
        let pending = host.ctx_mut().what_if.goal_preview.take();
        if let Some((basis, found_x)) = pending {
            let (si, vr, vc) = (basis.si, basis.vr, basis.vc);
            let ctx = host.ctx_mut();
            if !basis.matches(
                ctx.doc_uid,
                ctx.wb_epoch,
                *ctx.doc_gen,
                *ctx.sheet_idx,
                ctx.wb.sheets.get(si).map(|s| s.identity),
                ctx.what_if.goal_parameters(),
            ) {
                let msg = tr(
                    "数据或参数已变更，请重新求解",
                    "Data or parameters changed. Run Goal Seek again.",
                );
                let ctx = host.ctx_mut();
                ctx.what_if.goal_msg = msg.into();
                *ctx.status = msg.into();
            } else if host.cell_in_any_pivot(si, vr, vc) {
                let msg = tr(
                    "可变单元格位于数据透视表内，不能修改",
                    "Changing cell is inside a PivotTable and cannot be modified",
                );
                let ctx = host.ctx_mut();
                ctx.what_if.goal_msg = msg.into();
                *ctx.status = msg.into();
            } else if !host.write_preflight_on(si, &[(vr, vc)], tr("单变量求解", "Goal Seek")) {
                let ctx = host.ctx_mut();
                ctx.what_if.goal_msg = ctx.status.clone();
            } else {
                match host.commit_goal_seek_value(si, vr, vc, found_x, tr("单变量求解", "Goal Seek"))
                {
                    Ok(_) => {
                        let ctx = host.ctx_mut();
                        *ctx.status = if en {
                            format!("Goal Seek accepted: {} = {:.6}", cell_name(vr, vc), found_x)
                        } else {
                            format!("已接受单变量求解：{} = {:.6}", cell_name(vr, vc), found_x)
                        };
                        if ctx.wb.calc_manual {
                            ctx.status.push_str(tr(
                                "（手动计算模式，按 F9 更新目标单元格）",
                                " (manual calculation: press F9 to update the target cell)",
                            ));
                        }
                        ctx.what_if.goal_dlg = false;
                    }
                    Err(e) => {
                        let ctx = host.ctx_mut();
                        ctx.what_if.goal_msg = if e.is_empty() { ctx.status.clone() } else { e };
                    }
                }
            }
        }
        return;
    }
    let has_preview_now = host.ctx_mut().what_if.goal_preview.is_some();
    if revert_preview || (!open && has_preview_now) {
        let ctx = host.ctx_mut();
        if ctx.what_if.goal_preview.take().is_some() {
            ctx.what_if.goal_msg = tr(
                "已还原可变单元格原值",
                "Restored original value of changing cell",
            )
            .into();
            *ctx.status = tr(
                "单变量求解已取消并还原原值",
                "Goal Seek canceled and original value restored",
            )
            .into();
        }
        if !open {
            ctx.calc.bg_goal_seek_rx = None;
            ctx.what_if.goal_dlg = false;
        }
        return;
    }
    if solve {
        let (t, v, goal, big_wb) = {
            let ctx = host.ctx_mut();
            let t = parse_addr(&ctx.what_if.goal_target);
            let v = parse_addr(&ctx.what_if.goal_input);
            let goal = ctx.what_if.goal_goal.trim().parse::<f64>();
            let big_wb = ctx.wb.sheets.iter().map(|s| s.len()).sum::<usize>()
                > crate::recalc_sched::SYNC_RECALC_CELL_THRESHOLD;
            (t, v, goal, big_wb)
        };
        match (t, v, goal) {
            (Some((tr_row, tc)), Some((vr, vc)), Ok(g)) => {
                let si_chk = *host.ctx_mut().sheet_idx;
                if host.cell_in_any_pivot(si_chk, vr, vc) {
                    host.ctx_mut().what_if.goal_msg = tr(
                        "可变单元格位于数据透视表内，不能修改",
                        "Changing cell is inside a PivotTable and cannot be modified",
                    )
                    .into();
                } else if !host.write_preflight(&[(vr, vc)], tr("单变量求解", "Goal Seek")) {
                    let ctx = host.ctx_mut();
                    ctx.what_if.goal_msg = ctx.status.clone();
                } else if big_wb {
                    let shared_deps = host.fresh_deps_for_worker();
                    let ctx = host.ctx_mut();
                    let si = *ctx.sheet_idx;
                    let Some(orig) = cell_num(ctx.wb, si, vr, vc) else {
                        ctx.what_if.goal_msg = tr(
                            "可变单元格必须包含数值",
                            "Changing cell must contain a number",
                        )
                        .into();
                        return;
                    };
                    let basis = goal_basis(&ctx, vr, vc);
                    let mut wb_bg = ctx.wb.clone_for_calc();
                    let (tx, rx) = std::sync::mpsc::channel();
                    ctx.calc.bg_goal_seek_rx = Some(rx);
                    ctx.what_if.goal_msg =
                        tr("正在后台迭代求解…", "Solving in background...").into();
                    *ctx.status = tr(
                        "正在后台执行单变量求解…",
                        "Running Goal Seek in background...",
                    )
                    .into();
                    let wake = egui_ctx.clone();
                    crate::bg_gate::spawn_named("cellan-small-dialogs-what-if-formula", move || {
                        let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
                        let deps_bg = match shared_deps {
                            Some(d) => Arc::new(d.fork_isolated()),
                            None => Arc::new(sheetcore::formula::deps::Deps::build(&wb_bg)),
                        };
                        let eval = |wb: &mut Workbook, x: f64| -> Option<f64> {
                            wb.sheet_mut(si).set(
                                vr,
                                vc,
                                Cell {
                                    value: Value::Number(x),
                                    formula: None,
                                },
                            );
                            sheetcore::formula::recalc_dirty(wb, &deps_bg, &[(si, vr, vc)]);
                            match wb.sheet(si).value(tr_row, tc) {
                                Value::Number(v) => Some(v - g),
                                _ => None,
                            }
                        };
                        let res = (|| -> Result<f64, String> {
                            let mut x0 = orig;
                            let mut f0 = eval(&mut wb_bg, x0).ok_or_else(|| {
                                if en {
                                    "Set cell is not a number (formula may contain an error)"
                                } else {
                                    "目标单元格不是数字（公式可能出错）"
                                }
                                .to_string()
                            })?;
                            if f0.abs() < 1e-9 {
                                return Ok(x0);
                            }
                            let step = if x0.abs() > 1e-9 { x0.abs() * 0.1 } else { 1.0 };
                            let mut x1 = x0 + step;
                            let mut f1 = eval(&mut wb_bg, x1).ok_or_else(|| {
                                if en {
                                    "Set cell is not a number"
                                } else {
                                    "目标单元格不是数字"
                                }
                                .to_string()
                            })?;
                            let mut lo = f64::NAN;
                            let mut hi = f64::NAN;
                            for _ in 0..60 {
                                if f1.abs() < 1e-9 {
                                    return Ok(x1);
                                }
                                if f0.abs() < 1e-9 {
                                    return Ok(x0);
                                }
                                if f0 * f1 < 0.0 {
                                    lo = x0;
                                    hi = x1;
                                }
                                let denom = f1 - f0;
                                let mut next = if denom.abs() > 1e-15 {
                                    x1 - f1 * (x1 - x0) / denom
                                } else {
                                    f64::NAN
                                };
                                if !next.is_finite()
                                    || (lo.is_finite()
                                        && hi.is_finite()
                                        && (next < lo.min(hi) || next > lo.max(hi)))
                                {
                                    next = if lo.is_finite() && hi.is_finite() {
                                        (lo + hi) * 0.5
                                    } else {
                                        x1 + step
                                    };
                                }
                                x0 = x1;
                                f0 = f1;
                                x1 = next;
                                f1 = eval(&mut wb_bg, x1).ok_or_else(|| {
                                    if en {
                                        "Set cell is not a number"
                                    } else {
                                        "目标单元格不是数字"
                                    }
                                    .to_string()
                                })?;
                                if (x1 - x0).abs() < 1e-12 * (1.0 + x1.abs()) {
                                    break;
                                }
                            }
                            if f1.abs() < 1e-6 {
                                Ok(x1)
                            } else if en {
                                Err(format!("No solution found (last residual {f1:.6})"))
                            } else {
                                Err(format!("未找到可行解（末次偏差 {f1:.6}）"))
                            }
                        })();
                        let _ = tx.send(crate::doc_session::BgGoalSeekDone { basis, res });
                        wake.request_repaint();
                    });
                } else {
                    let solve_res = {
                        let ctx = host.ctx_mut();
                        let si = *ctx.sheet_idx;
                        let deps_opt = ctx.calc.deps_built.then(|| ctx.calc.deps.as_ref());
                        goal_seek_solve_isolated(ctx.wb, deps_opt, si, tr_row, tc, g, vr, vc)
                    };
                    match solve_res {
                        Ok((x, achieved)) => {
                            let ctx = host.ctx_mut();
                            ctx.what_if.goal_preview = Some((goal_basis(&ctx, vr, vc), x));
                            ctx.what_if.goal_msg = if en {
                                format!(
                                    "Preview: {} = {:.6} (target {:.6}, current {:.6}). Click Accept or Revert.",
                                    cell_name(vr, vc),
                                    x,
                                    g,
                                    achieved
                                )
                            } else {
                                format!(
                                    "求解预览：{} = {:.6}（目标值 {:.6}，当前值 {:.6}）。请点击「接受结果」或「还原原值」。",
                                    cell_name(vr, vc),
                                    x,
                                    g,
                                    achieved
                                )
                            };
                            *ctx.status = if en {
                                format!("Goal Seek preview: {} = {:.6}", cell_name(vr, vc), x)
                            } else {
                                format!("单变量求解预览：{} = {:.6}", cell_name(vr, vc), x)
                            };
                        }
                        Err(e) => host.ctx_mut().what_if.goal_msg = e,
                    }
                }
            }
            _ => {
                host.ctx_mut().what_if.goal_msg = tr(
                    "单元格引用或目标值无效",
                    "Invalid cell reference or target value",
                )
                .into()
            }
        }
    }
    if !open {
        let ctx = host.ctx_mut();
        ctx.calc.bg_goal_seek_rx = None;
        ctx.what_if.goal_dlg = false;
    }
}

// ============================================================================
// 2. 方案管理器与方案摘要
// ============================================================================

fn translate_scenario_capture_err(msg: String) -> String {
    if !crate::i18n::is_en() {
        return msg;
    }
    if msg == "可变单元格地址无效" {
        return "Invalid changing cells reference".to_string();
    }
    if let Some(rest) = msg
        .strip_prefix("每个方案最多可以使用 32 个可变单元格，当前选中了 ")
        .and_then(|s| s.strip_suffix(" 个"))
    {
        return format!("A scenario can have at most 32 changing cells (selected {rest})");
    }
    msg
}

// Imported names may differ only by surrounding spaces. Reuse an exact name
// before normalizing a newly typed name.
fn scenario_name<'a>(list: &[sheetcore::scenarios::Scenario], raw: &'a str) -> &'a str {
    if list.iter().any(|entry| entry.name == raw) { raw } else { raw.trim() }
}

fn scenario_for_save(
    sheet: &sheetcore::Sheet,
    name: &str,
    comment: &str,
    range: &str,
    replace_values: bool,
) -> Result<sheetcore::scenarios::Scenario, String> {
    if name.is_empty() {
        return Err(crate::i18n::pick("名称不能为空", "Scenario name cannot be empty").into());
    }
    if !replace_values && let Some(saved) = sheet.scenarios.iter().find(|s| s.name == name) {
        let mut edited = saved.clone();
        edited.comment = comment.into();
        return Ok(edited);
    }
    let rect = parse_rect(range).ok_or_else(|| crate::i18n::pick(
        "可变单元格引用无效（示例：A1:C3）",
        "Invalid changing cells reference (e.g. A1:C3)",
    ).to_owned())?;
    sheetcore::scenarios::capture(sheet, name, comment, rect)
        .map_err(|err| translate_scenario_capture_err(err.to_string()))
}

/// 方案管理器：保存/显示/删除/摘要。
pub(crate) fn scenario_window<H: WhatIfFormulaHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut replace_values = false;
    let (open, do_add, do_show, do_del, do_summary) = {
        let ctx = host.ctx_mut();
        if !ctx.what_if.scen_dlg {
            return;
        }
        let mut open = true;
        let mut do_add = false;
        let mut do_show = false;
        let mut do_del = false;
        let mut do_summary = false;
        let list = &ctx.wb.sheet(*ctx.sheet_idx).scenarios;
        let mut sel = ctx.what_if.scen_sel;
        let lbl_w = if en { 104.0_f32 } else { 76.0_f32 };
        ui_kit::window(
            egui_ctx,
            tr("方案管理器", "Scenario Manager"),
            if en { 660.0_f32 } else { 600.0_f32 },
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("已保存的方案", "Saved Scenarios"));
                ui.add_space(2.0);
                ui.label(
                    egui::RichText::new(tr(
                        "单击可载入名称与备注进行编辑：",
                        "Click a scenario to load its name and comment below:",
                    ))
                    .size(11.0)
                    .color(pal.text_weak),
                );
                ui.add_space(6.0);
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("scenario_list_scroll")
                        .max_height(150.0)
                        .auto_shrink([false, false])
                        .show(ui, |ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            if list.is_empty() {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(tr(
                                        "暂无已保存的方案",
                                        "No scenarios defined",
                                    ))
                                    .size(12.0)
                                    .color(pal.text_weak),
                                );
                                ui.add_space(4.0);
                            }
                            for (i, sc) in list.iter().enumerate() {
                                let mut label = if en {
                                    let unit = if sc.cells.len() == 1 { "cell" } else { "cells" };
                                    format!("{} ({} {unit})", sc.name, sc.cells.len())
                                } else {
                                    format!("{}（{} 个单元格）", sc.name, sc.cells.len())
                                };
                                if !sc.comment.is_empty() {
                                    label.push_str(&format!(" — {}", sc.comment));
                                }
                                let row_w = ui.available_width();
                                if ui_kit::dialog_nav_row(ui, row_w, 26.0, sel == Some(i), &label)
                                    .clicked()
                                {
                                    sel = Some(i);
                                    ctx.what_if.scen_name = sc.name.clone();
                                    ctx.what_if.scen_comment = sc.comment.clone();
                                }
                            }
                        });
                });
            });
            ui.add_space(8.0);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_section_title(ui, tr("方案设置", "Scenario Details"));
                ui.horizontal(|ui| {
                    ui.add_sized([lbl_w, 20.0_f32], egui::Label::new(tr("名称:", "Name:")));
                    let r = ui_kit::singleline_edit(ui, &mut ctx.what_if.scen_name, |te| {
                        te.desired_width(240.0)
                    });
                    ui_kit::autofocus(ui, &r);
                });
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("备注:", "Comment:")),
                    );
                    ui_kit::singleline_edit(ui, &mut ctx.what_if.scen_comment, |te| {
                        te.desired_width(240.0)
                    });
                });
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("可变单元格:", "Changing cells:")),
                    );
                    ui_kit::singleline_edit(ui, &mut ctx.what_if.scen_range, |te| {
                        te.desired_width(120.0)
                    });
                    let existing_name = scenario_name(list, &ctx.what_if.scen_name);
                    if list.iter().any(|s| s.name == existing_name) {
                        if ui_kit::secondary_button(ui, tr("用此区域的当前值覆盖方案", "Replace values from this range")).clicked() {
                            replace_values = true;
                            do_add = true;
                        }
                    } else {
                        ui.label(egui::RichText::new(tr("例如 A1:C3", "e.g. A1:C3")).small().color(pal.text_weak));
                    }
                });
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("结果单元格:", "Result cells:")),
                    );
                    ui_kit::singleline_edit(ui, &mut ctx.what_if.scen_result, |te| {
                        te.desired_width(120.0)
                    });
                    ui.label(
                        egui::RichText::new(tr(
                            "可选，在方案摘要中一并列出这些单元格的结果",
                            "Optional: include these cells' values for each scenario in Summary",
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    );
                });
            });
            if !ctx.what_if.scen_msg.is_empty() {
                ui.add_space(8.0);
                ui_kit::state_banner(ui, ui_kit::StateKind::Info, &ctx.what_if.scen_msg, "");
            }
            let summary_busy = ctx.calc.bg_scenario_summary_rx.is_some();
            ui_kit::footer_split(
                ui,
                |ui| {
                    let act_btn = |ui: &mut egui::Ui, label: &str, enabled: bool| -> bool {
                        ui.add_enabled_ui(enabled, |ui| ui_kit::secondary_button(ui, label))
                            .inner
                            .clicked()
                    };
                    let existing_name = scenario_name(list, &ctx.what_if.scen_name);
                    let save_label = if list.iter().any(|s| s.name == existing_name) {
                        tr("保存备注", "Save comment")
                    } else {
                        tr("添加", "Add")
                    };
                    if act_btn(ui, save_label, true) {
                        do_add = true;
                    }
                    if act_btn(ui, tr("显示", "Show"), sel.is_some()) {
                        do_show = true;
                    }
                    if act_btn(ui, tr("删除", "Delete"), sel.is_some()) {
                        do_del = true;
                    }
                    if act_btn(ui, tr("摘要", "Summary"), !summary_busy) {
                        do_summary = true;
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                        ctx.calc.bg_scenario_summary_rx = None;
                        ctx.what_if.scen_dlg = false;
                    }
                },
            );
        });
        ctx.what_if.scen_sel = sel;
        (open, do_add, do_show, do_del, do_summary)
    };
    if (do_add || do_del)
        && !host.write_preflight_op(
            &[],
            tr("编辑方案", "Edit scenarios"),
            sheetcore::protection::ProtOp::EditScenarios,
        )
    {
        let ctx = host.ctx_mut();
        ctx.what_if.scen_msg = ctx.status.clone();
        return;
    }
    if do_add {
        let planned = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let name = scenario_name(&ctx.wb.sheet(si).scenarios, &ctx.what_if.scen_name).to_owned();
            let sc = match scenario_for_save(
                ctx.wb.sheet(si),
                &name,
                ctx.what_if.scen_comment.trim(),
                &ctx.what_if.scen_range,
                replace_values,
            ) {
                Ok(sc) => sc,
                Err(err) => {
                    ctx.what_if.scen_msg = err;
                    return;
                }
            };
            let n = sc.cells.len();
            let Some(before) = ctx.wb.capture_scenario_state(si) else {
                return;
            };
            let sh = ctx.wb.sheet(si);
            let mut next_list = sh.scenarios.clone();
            let next_settings = sh.scenario_settings.clone();
            let mut mutated = false;
            if let Some(existing) = next_list.iter_mut().find(|x| x.name == name) {
                if existing.comment != sc.comment || existing.cells != sc.cells {
                    existing.replace_inputs(sc);
                    mutated = true;
                }
            } else {
                next_list.push(sc);
                mutated = true;
            }
            let after = sheetcore::sync::ScenarioState::from_parts(
                &next_list,
                &next_settings,
            );
            (si, name, n, mutated, before, after)
        };
        {
            let (si, name, n, mutated, before, after) = planned;
            let res = if mutated {
                host.commit_peer_eq_meta(
                    si,
                    tr("保存方案", "Save scenario"),
                    sheetcore::sync::SheetMetaKind::Scenarios {
                        before: Box::new(before),
                        after: Box::new(after),
                    },
                )
            } else {
                Ok(false)
            };
            match res {
                Ok(_) => {
                    let ctx = host.ctx_mut();
                    ctx.what_if.scen_msg = if en {
                        format!("Saved scenario \"{name}\" ({n} cells)")
                    } else {
                        format!("已保存方案「{name}」（{n} 个单元格）")
                    };
                    *ctx.status = if en {
                        format!("Scenario \"{name}\" saved")
                    } else {
                        format!("方案「{name}」已保存")
                    };
                }
                Err(e) => {
                    host.ctx_mut().what_if.scen_msg = e;
                }
            }
        }
    }
    if do_show {
        if let Some(i) = host.ctx_mut().what_if.scen_sel {
            show_scenario(host, i);
        }
    }
    if do_del {
        let planned = {
            let ctx = host.ctx_mut();
            if let Some(i) = ctx.what_if.scen_sel {
                let si = *ctx.sheet_idx;
                let sh = ctx.wb.sheet(si);
                if i < sh.scenarios.len() {
                    let before = ctx.wb.capture_scenario_state(si);
                    let mut next_list = sh.scenarios.clone();
                    let mut next_settings = sh.scenario_settings.clone();
                    let n = next_list.remove(i).name;
                    next_settings.removed(i, next_list.len());
                    let after = sheetcore::sync::ScenarioState::from_parts(
                        &next_list,
                        &next_settings,
                    );
                    before.map(|b| (si, n, b, after))
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((si, n, before, after)) = planned {
            match host.commit_peer_eq_meta(
                si,
                tr("删除方案", "Delete scenario"),
                sheetcore::sync::SheetMetaKind::Scenarios {
                    before: Box::new(before),
                    after: Box::new(after),
                },
            ) {
                Ok(_) => {
                    let ctx = host.ctx_mut();
                    ctx.what_if.scen_sel = None;
                    ctx.what_if.scen_msg = if en {
                        format!("Deleted scenario \"{n}\"")
                    } else {
                        format!("已删除方案「{n}」")
                    };
                }
                Err(e) => {
                    host.ctx_mut().what_if.scen_msg = e;
                }
            }
        }
    }
    if do_summary {
        let res = host.ctx_mut().what_if.scen_result.trim().to_owned();
        match build_scenario_summary_with_ctx(host, Some(egui_ctx), &res) {
            Ok(ScenarioSummaryOutcome::Completed(name)) => {
                let ctx = host.ctx_mut();
                ctx.what_if.scen_msg = if ctx.has_net {
                    if en {
                        format!("Submitted summary sheet \"{name}\"")
                    } else {
                        format!("已提交生成摘要表「{name}」")
                    }
                } else if en {
                    format!("Generated summary in \"{name}\"")
                } else {
                    format!("已在「{name}」里生成摘要")
                };
                if !ctx.has_net {
                    *ctx.status = if en {
                        format!("Scenario summary created: {name}")
                    } else {
                        format!("方案摘要已生成：{name}")
                    };
                }
            }
            Ok(ScenarioSummaryOutcome::RunningBg) => {}
            Err(e) => host.ctx_mut().what_if.scen_msg = e,
        }
    }
    if !open {
        let ctx = host.ctx_mut();
        ctx.calc.bg_scenario_summary_rx = None;
        ctx.what_if.scen_dlg = false;
    }
}

pub(crate) fn show_scenario<H: WhatIfFormulaHost>(host: &mut H, index: usize) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (sheet_index, sc, keys) = {
        let ctx = host.ctx_mut();
        let sheet_index = *ctx.sheet_idx;
        let Some(sc) = ctx.wb.sheet(sheet_index).scenarios.get(index).cloned() else {
            return;
        };
        let mut keys: Vec<_> = sc.cells.iter().map(|(key, _)| *key).collect();
        keys.sort_unstable();
        keys.dedup();
        (sheet_index, sc, keys)
    };
    if !host.write_preflight(&keys, tr("显示方案", "Show scenario")) {
        let ctx = host.ctx_mut();
        ctx.what_if.scen_msg = ctx.status.clone();
        return;
    }
    if keys
        .iter()
        .any(|&(r, c)| host.cell_in_any_pivot(sheet_index, r, c))
    {
        let ctx = host.ctx_mut();
        *ctx.status = tr(
            "方案将覆盖透视表结果，未执行",
            "This scenario would overwrite PivotTable output.",
        )
        .into();
        ctx.what_if.scen_msg = ctx.status.clone();
        return;
    }
    let before = host.txn_begin(&keys);
    let deltas = {
        let ctx = host.ctx_mut();
        let sheet = ctx.wb.sheet_mut(sheet_index);
        for ((row, col), v) in &sc.cells {
            let cell = sheetcore::Cell {
                value: sheetcore::scenarios::apply_value(v),
                formula: None,
            };
            if sheet
                .get(*row, *col)
                .map(|c| c.into_owned())
                .unwrap_or_default()
                != cell
            {
                sheet.set(*row, *col, cell);
            }
        }
        sheetcore::undo::finish(before, sheet)
    };
    if !deltas.is_empty() {
        let changed: Vec<_> = deltas.iter().map(|d| (sheet_index, d.row, d.col)).collect();
        let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
        host.record_deltas(tr("显示方案", "Show scenario"), deltas);
        host.recalc_and_broadcast(&changed);
    }
    let ctx = host.ctx_mut();
    ctx.what_if.scen_msg = if en {
        format!("Showing scenario \"{}\"", sc.name)
    } else {
        format!("已显示方案「{}」", sc.name)
    };
    *ctx.status = ctx.what_if.scen_msg.clone();
}

/// 方案摘要执行结果（小工作簿或无结果单元格同步直出，大工作簿后台计算）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScenarioSummaryOutcome {
    Completed(String),
    RunningBg,
}

fn commit_scenario_summary_sheet<H: WhatIfFormulaHost>(
    host: &mut H,
    focus: (usize, u32, u32),
    keys: &[(u32, u32)],
    result_cells: &[(u32, u32)],
    list: &[sheetcore::scenarios::Scenario],
    rows: &[Vec<Value>],
) -> Result<String, String> {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (sh, base) = {
        let ctx = host.ctx_mut();
        let summary_title = tr("方案摘要", "Scenario Summary");
        let mut base = summary_title.to_string();
        let mut n = 1;
        while ctx.wb.sheets.iter().any(|s| s.name == base) {
            n += 1;
            base = if en {
                format!("Scenario Summary {n}")
            } else {
                format!("方案摘要{n}")
            };
        }
        let sh = sheetcore::scenarios::build_summary_sheet(
            &base,
            summary_title,
            keys,
            result_cells,
            list,
            rows,
        );
        (sh, base)
    };
    let applied_locally = host.append_sheet_tab(
        sh,
        tr("生成方案摘要", "Create Scenario Summary"),
        focus,
    )?;
    if applied_locally {
        let idx = host.ctx_mut().wb.sheets.len().saturating_sub(1);
        if host.switch_sheet_view(idx) {
            let ctx = host.ctx_mut();
            *ctx.sel = (0, 0);
            *ctx.sel_end = (0, 0);
        }
    }
    Ok(base)
}

/// 生成「方案摘要」工作表（同步入口，供测试与无头探针调用）。
/// 已有 `ctx.calc.deps_built` 时通过 `fork_isolated()` 复用，避免无条件重调 `Deps::build`。
pub(crate) fn build_scenario_summary<H: WhatIfFormulaHost>(
    host: &mut H,
    results: &str,
) -> Result<String, String> {
    match build_scenario_summary_with_ctx(host, None, results)? {
        ScenarioSummaryOutcome::Completed(name) => Ok(name),
        ScenarioSummaryOutcome::RunningBg => Ok(String::new()),
    }
}

/// 生成「方案摘要」工作表（交互入口）：
/// - 已有 `ctx.calc.deps_built` 时优先 `fork_isolated()` 复用；
/// - 大工作簿（`> 2_000` 格）且带结果单元格时卸载至后台线程计算，算完回 UI 线程经既有事务建表。
pub(crate) fn build_scenario_summary_with_ctx<H: WhatIfFormulaHost>(
    host: &mut H,
    egui_ctx: Option<&egui::Context>,
    results: &str,
) -> Result<ScenarioSummaryOutcome, String> {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if !host.can_change_sheets() {
        return Err(host.ctx_mut().status.clone());
    }
    let shared_deps = host.fresh_deps_for_worker();
    let (si, focus, keys, result_cells, scenarios, total_cells) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let focus = (si, ctx.sel.0, ctx.sel.1);
        let list = &ctx.wb.sheet(si).scenarios;
        if list.is_empty() {
            return Err(tr("请先添加至少一个方案", "No scenarios yet. Add a scenario first.").into());
        }
        let mut keys: Vec<_> = list
            .iter()
            .flat_map(|sc| sc.cells.iter().map(|(key, _)| *key))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut result_cells = Vec::new();
        for range in results.split_whitespace() {
            let (r1, c1, r2, c2) = parse_rect(range).ok_or_else(|| {
                if en {
                    format!("Invalid result cell reference: {range}")
                } else {
                    format!("结果单元格地址无效：{range}")
                }
            })?;
            for r in r1..=r2 {
                for c in c1..=c2 {
                    if !result_cells.contains(&(r, c)) {
                        result_cells.push((r, c));
                    }
                    if result_cells.len() > 32 {
                        return Err(tr(
                            "每个方案摘要最多可指定 32 个结果单元格",
                            "At most 32 result cells can be included in a Scenario Summary",
                        )
                        .into());
                    }
                }
            }
        }
        if keys.len() + result_cells.len() + 1 > sheetcore::sync::MAX_COLS as usize
            || list.len() + 2 > sheetcore::sync::MAX_ROWS as usize
        {
            return Err(tr(
                "方案摘要超过工作表的行列上限",
                "Scenario summary exceeds worksheet row/column limits",
            )
            .into());
        }
        let total_cells: usize = ctx.wb.sheets.iter().map(|s| s.len()).sum();
        (si, focus, keys, result_cells, list.clone(), total_cells)
    };

    if let Some(wake_ctx) = egui_ctx
        && !result_cells.is_empty()
        && total_cells > crate::recalc_sched::SYNC_RECALC_CELL_THRESHOLD
    {
        let ctx = host.ctx_mut();
        let doc_uid = ctx.doc_uid;
        let wb_epoch = ctx.wb_epoch;
        let doc_gen = *ctx.doc_gen;
        let sheet_identity = ctx.wb.sheet(si).identity;
        let wb_bg = ctx.wb.clone_for_calc();
        let (tx, rx) = std::sync::mpsc::channel();
        ctx.calc.bg_scenario_summary_rx = Some(rx);
        ctx.what_if.scen_msg =
            tr("正在后台计算方案摘要…", "Calculating Scenario Summary in background...").into();
        *ctx.status = ctx.what_if.scen_msg.clone();
        let wake = wake_ctx.clone();
        crate::bg_gate::spawn_named("cellan-small-dialogs-what-if-formula", move || {
            let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
            let rows = sheetcore::scenarios::evaluate_summary_rows(
                &wb_bg,
                si,
                &scenarios,
                &result_cells,
                shared_deps,
            );
            let _ = tx.send(crate::doc_session::BgScenarioSummaryDone {
                doc_uid,
                wb_epoch,
                doc_gen,
                sheet_identity,
                focus,
                keys,
                result_cells,
                scenarios,
                rows,
            });
            wake.request_repaint();
        });
        return Ok(ScenarioSummaryOutcome::RunningBg);
    }

    let rows = {
        let ctx = host.ctx_mut();
        sheetcore::scenarios::evaluate_summary_rows(
            ctx.wb,
            si,
            &scenarios,
            &result_cells,
            shared_deps,
        )
    };
    let name = commit_scenario_summary_sheet(host, focus, &keys, &result_cells, &scenarios, &rows)?;
    Ok(ScenarioSummaryOutcome::Completed(name))
}

/// 轮询后台方案摘要结果：校验文档与工作表版本未过期后通过既有事务新建摘要表。
pub(crate) fn poll_bg_scenario_summary<H: WhatIfFormulaHost>(host: &mut H) {
    let done_opt = {
        let ctx = host.ctx_mut();
        let Some(rx) = &ctx.calc.bg_scenario_summary_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(done) => {
                ctx.calc.bg_scenario_summary_rx = None;
                Some(done)
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                ctx.calc.bg_scenario_summary_rx = None;
                None
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
        }
    };
    let Some(done) = done_opt else { return };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let fresh = {
        let ctx = host.ctx_mut();
        let cur_id = ctx.wb.sheets.get(*ctx.sheet_idx).map(|s| s.identity);
        done.doc_uid == ctx.doc_uid
            && done.wb_epoch == ctx.wb_epoch
            && done.doc_gen == *ctx.doc_gen
            && cur_id == Some(done.sheet_identity)
    };
    if !fresh {
        let ctx = host.ctx_mut();
        let msg = tr(
            "工作簿或工作表已变更，已放弃过期的方案摘要结果",
            "Workbook or sheet changed; discarded stale Scenario Summary result",
        );
        ctx.what_if.scen_msg = msg.into();
        *ctx.status = msg.into();
        return;
    }
    if host.is_editing() {
        let ctx = host.ctx_mut();
        let msg = tr(
            "正在编辑单元格，已放弃方案摘要结果",
            "Cell editing in progress; discarded Scenario Summary result",
        );
        ctx.what_if.scen_msg = msg.into();
        *ctx.status = msg.into();
        return;
    }
    if !host.can_change_sheets() {
        let ctx = host.ctx_mut();
        ctx.what_if.scen_msg = ctx.status.clone();
        return;
    }
    match commit_scenario_summary_sheet(
        host,
        done.focus,
        &done.keys,
        &done.result_cells,
        &done.scenarios,
        &done.rows,
    ) {
        Ok(name) => {
            let ctx = host.ctx_mut();
            ctx.what_if.scen_msg = if ctx.has_net {
                if en {
                    format!("Submitted summary sheet \"{name}\"")
                } else {
                    format!("已提交生成摘要表「{name}」")
                }
            } else if en {
                format!("Generated summary in \"{name}\"")
            } else {
                format!("已在「{name}」里生成摘要")
            };
            if !ctx.has_net {
                *ctx.status = if en {
                    format!("Scenario summary created: {name}")
                } else {
                    format!("方案摘要已生成：{name}")
                };
            }
        }
        Err(e) => {
            let ctx = host.ctx_mut();
            ctx.what_if.scen_msg = e.clone();
            *ctx.status = e;
        }
    }
}

// ============================================================================
// 3. 动态模拟运算表（Data Table）
// ============================================================================

/// 模拟运算表执行结果（小工作簿同步直出，大工作簿后台求值）。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum DataTableOutcome {
    Completed(String, usize),
    RunningBg,
}

fn data_table_mode_label(mode: &str) -> String {
    let tr = crate::i18n::pick;
    match mode {
        "two" => tr("双变量动态模拟运算表", "Two-variable dynamic data table"),
        "col" => tr("单变量（列）动态模拟运算表", "One-variable (column) dynamic data table"),
        _ => tr("单变量（行）动态模拟运算表", "One-variable (row) dynamic data table"),
    }
    .to_string()
}

fn preflight_data_table_target<H: WhatIfFormulaHost>(
    host: &mut H,
    si: usize,
    out_rect: (u32, u32, u32, u32),
    out_keys: &[(u32, u32)],
    label: &str,
) -> Result<(), String> {
    let tr = crate::i18n::pick;
    if !host.write_preflight(out_keys, label) {
        return Err(host.ctx_mut().status.clone());
    }
    let (or1, oc1, or2, oc2) = out_rect;
    for r in or1..=or2 {
        for c in oc1..=oc2 {
            if host.cell_in_any_pivot(si, r, c) {
                let msg = tr(
                    "不能在数据透视表区域内创建模拟运算表",
                    "Cannot create a Data Table overlapping a PivotTable",
                )
                .to_string();
                *host.ctx_mut().status = msg.clone();
                return Err(msg);
            }
        }
    }
    let ctx = host.ctx_mut();
    let sh = ctx.wb.sheet(si);
    if !sh.merges.overlapping_rect(or1, oc1, or2, oc2).is_empty() {
        let msg = tr(
            "模拟运算表输出区域不能包含合并单元格",
            "Data Table output range cannot overlap merged cells",
        )
        .to_string();
        *ctx.status = msg.clone();
        return Err(msg);
    }
    if sh.hidden_rows.intersects_range(or1, or2) {
        let msg = tr(
            "模拟运算表输出区域包含筛选隐藏行，请先取消筛选后再试",
            "Data Table output range includes filter-hidden rows; clear the filter first",
        )
        .to_string();
        *ctx.status = msg.clone();
        return Err(msg);
    }
    for &(_, (ar1, ac1, ar2, ac2)) in &sh.arrays {
        let (r1, r2) = (ar1.min(ar2), ar1.max(ar2));
        let (c1, c2) = (ac1.min(ac2), ac1.max(ac2));
        let overlaps = r1 <= or2 && or1 <= r2 && c1 <= oc2 && oc1 <= c2;
        let fully_covered = r1 >= or1 && r2 <= or2 && c1 >= oc1 && c2 <= oc2;
        if overlaps && !fully_covered {
            let msg = tr(
                "不能只修改数组公式的一部分，不能创建模拟运算表",
                "Cannot change part of an array formula when creating a Data Table",
            )
            .to_string();
            *ctx.status = msg.clone();
            return Err(msg);
        }
    }
    Ok(())
}

/// 模拟运算表：列式单变量 / 行式单变量 / 双变量三种版式，按选区形状自动判断。
/// 末尾经 `apply_tx_effects` 触发自适应异步重算与依赖图刷新，取消 UI 线程无条件同步 `Deps::build_after_recalc`。
pub(crate) fn data_table_run<H: WhatIfFormulaHost>(
    host: &mut H,
    row_in: Option<(u32, u32)>,
    col_in: Option<(u32, u32)>,
) -> Result<(String, usize), String> {
    let tr = crate::i18n::pick;
    let (r1, c1, r2, c2) = host.sel_rect();
    let (mode, out_rect, si, out_keys, table_formula) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        if c1 == c2 || r1 == r2 {
            return Err(tr(
                "请选中输入值、公式及结果区域",
                "Select the input values, formula, and result range",
            )
            .into());
        }
        let (mode, out_rect) = match (row_in, col_in) {
            (Some(_), Some(_)) if sh.formula_of(r1, c1).is_some() => ("two", (r1 + 1, c1 + 1, r2, c2)),
            (Some(_), None) if (r1 + 1..=r2).all(|r| sh.formula_of(r, c1).is_some()) => {
                ("row", (r1 + 1, c1 + 1, r2, c2))
            }
            (None, Some(_)) if (c1 + 1..=c2).all(|c| sh.formula_of(r1, c).is_some()) => {
                ("col", (r1 + 1, c1 + 1, r2, c2))
            }
            // Existing files and keyboard workflows also select the input column and
            // result body, with the formula row immediately above the selection.
            (None, Some(_)) if r1 > 0 && (c1 + 1..=c2).all(|c| sh.formula_of(r1 - 1, c).is_some()) => {
                ("col", (r1, c1 + 1, r2, c2))
            }
            (None, None) => {
                return Err(tr(
                    "请指定行输入或列输入单元格",
                    "Specify a row input cell and/or column input cell",
                )
                .into());
            }
            _ => {
                return Err(tr(
                    "请检查公式位置：双变量公式位于左上角，单变量公式位于输入列右上方或输入行左下方",
                    "Check formula position: top-left corner for a two-variable table, top of result columns for a column-input table, or left of result rows for a row-input table",
                )
                .into());
            }
        };
        let (top, left, bottom, right) = out_rect;
        if u64::from(bottom - top + 1) * u64::from(right - left + 1) > 5000 {
            return Err(tr(
                "模拟运算表输出区域超过 5000 个单元格上限，请缩小选区范围",
                "Data table output exceeds the 5,000-cell limit. Please select a smaller range.",
            )
            .into());
        }
        if row_in.is_some() && row_in == col_in
            || [row_in, col_in]
                .into_iter()
                .flatten()
                .any(|(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
        {
            return Err(tr(
                "行、列输入应为选区外的不同单元格",
                "Row and column input cells must be distinct cells outside the selection",
            )
            .into());
        }
        let a1 = |pos: Option<(u32, u32)>| pos.map(|(r, c)| cell_name(r, c)).unwrap_or_default();
        let table_formula = format!("=TABLE({},{})", a1(row_in), a1(col_in));
        let (or1, oc1, or2, oc2) = out_rect;
        let out_keys = sheetcore::undo::rect_keys(or1, oc1, or2, oc2);
        (mode, out_rect, si, out_keys, table_formula)
    };
    preflight_data_table_target(
        host,
        si,
        out_rect,
        &out_keys,
        tr("创建模拟运算表", "Create Data Table"),
    )?;
    let was_shared_only = host.only_shared_cell_edits();
    let (done, should_broadcast, before_arrays_canonical) = {
        let ctx = host.ctx_mut();
        let (or1, oc1, or2, oc2) = out_rect;
        let before_cells = sheetcore::undo::capture(ctx.wb.sheet(si), si, &out_keys);
        let before_arrays = ctx.wb.sheet(si).arrays.clone();
        let before_arrays_canonical = ctx.wb.capture_legacy_arrays_canonical(si);
        let mut done = 0usize;
        let f_arc: Arc<str> = table_formula.into();
        {
            let sh = ctx.wb.sheet_mut(si);
            for r in or1..=or2 {
                for c in oc1..=oc2 {
                    sh.set(
                        r,
                        c,
                        Cell {
                            value: Value::Empty,
                            formula: Some(f_arc.clone()),
                        },
                    );
                    done += 1;
                }
            }
            let anchor = sheetcore::model::CellRef::new(or1, oc1);
            sh.arrays.retain(|&(a, (ar1, ac1, ar2, ac2))| {
                if a == anchor {
                    return false;
                }
                let (nr1, nr2) = (ar1.min(ar2), ar1.max(ar2));
                let (nc1, nc2) = (ac1.min(ac2), ac1.max(ac2));
                !(nr1 >= or1 && nr2 <= or2 && nc1 >= oc1 && nc2 <= oc2)
            });
            sh.arrays.push((anchor, out_rect));
        }
        sheetcore::formula::eval_data_tables_in_workbook(ctx.wb, None);
        let after_arrays = ctx.wb.sheet(si).arrays.clone();
        let deltas = sheetcore::undo::finish(before_cells, ctx.wb.sheet(si));
        ctx.undo.push_with_arrays(
            sheetcore::undo::Action {
                label: "模拟运算表".into(),
                merges: None,
                deltas,
                focus: (si, or1, oc1),
                snap_before: None,
                snap_after: None,
                by_site: 0,
                pictures: None,
                shapes: None,
                refresh_sizes: None,
            },
            Some(sheetcore::undo::ArrayEdit {
                sheet: si,
                before: before_arrays,
                after: after_arrays,
            }),
        );
        let should_broadcast = ctx.has_net || ctx.room_lost;
        ctx.wb.dirty = true;
        *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
        (done, should_broadcast, before_arrays_canonical)
    };
    host.apply_tx_effects(
        "模拟运算表",
        &sheetcore::tx::TxEffects {
            recalc: sheetcore::tx::RecalcScope::Full,
            invalidate_deps: true,
            touched_sheets: vec![si],
            ..sheetcore::tx::TxEffects::default()
        },
    );
    if should_broadcast {
        let broadcast_keys: Vec<(usize, u32, u32)> =
            out_keys.iter().map(|&(r, c)| (si, r, c)).collect();
        host.broadcast_cells(&broadcast_keys);
        if let Some(before_arr) = before_arrays_canonical {
            host.sync_legacy_arrays_meta(si, before_arr, was_shared_only);
        }
    }
    let label = match mode {
        "two" => tr("双变量动态模拟运算表", "Two-variable dynamic data table"),
        "col" => tr("单变量（列）动态模拟运算表", "One-variable (column) dynamic data table"),
        _ => tr("单变量（行）动态模拟运算表", "One-variable (row) dynamic data table"),
    };
    Ok((label.to_string(), done))
}

/// 模拟运算表（支持大工作簿后台求值）：
/// - 小簿（`<= 2_000` 格）或同步调用：走 `data_table_run` 原地求值并经自适应调度刷新依赖图；
/// - 大簿（`> 2_000` 格）且带 `egui_ctx`：将 `compute_data_table_snapshot` 卸载至后台线程，
///   算完回 UI 线程校验文档/工作表版本与权限后经统一事务提交。
pub(crate) fn data_table_run_with_ctx<H: WhatIfFormulaHost>(
    host: &mut H,
    egui_ctx: Option<&egui::Context>,
    row_in: Option<(u32, u32)>,
    col_in: Option<(u32, u32)>,
) -> Result<DataTableOutcome, String> {
    let total_cells: usize = {
        let ctx = host.ctx_mut();
        ctx.wb.sheets.iter().map(|s| s.len()).sum()
    };
    let Some(wake_ctx) = egui_ctx.filter(|_| {
        total_cells > crate::recalc_sched::SYNC_RECALC_CELL_THRESHOLD
    }) else {
        let (label, done) = data_table_run(host, row_in, col_in)?;
        return Ok(DataTableOutcome::Completed(label, done));
    };

    let tr = crate::i18n::pick;
    let (r1, c1, r2, c2) = host.sel_rect();
    let (mode, out_rect, si, out_keys, table_formula) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let sh = ctx.wb.sheet(si);
        if c1 == c2 || r1 == r2 {
            return Err(tr(
                "请选中输入值、公式及结果区域",
                "Select the input values, formula, and result range",
            )
            .into());
        }
        let (mode, out_rect) = match (row_in, col_in) {
            (Some(_), Some(_)) if sh.formula_of(r1, c1).is_some() => ("two", (r1 + 1, c1 + 1, r2, c2)),
            (Some(_), None) if (r1 + 1..=r2).all(|r| sh.formula_of(r, c1).is_some()) => {
                ("row", (r1 + 1, c1 + 1, r2, c2))
            }
            (None, Some(_)) if (c1 + 1..=c2).all(|c| sh.formula_of(r1, c).is_some()) => {
                ("col", (r1 + 1, c1 + 1, r2, c2))
            }
            (None, Some(_)) if r1 > 0 && (c1 + 1..=c2).all(|c| sh.formula_of(r1 - 1, c).is_some()) => {
                ("col", (r1, c1 + 1, r2, c2))
            }
            (None, None) => {
                return Err(tr(
                    "请指定行输入或列输入单元格",
                    "Specify a row input cell and/or column input cell",
                )
                .into());
            }
            _ => {
                return Err(tr(
                    "请检查公式位置：双变量公式位于左上角，单变量公式位于输入列右上方或输入行左下方",
                    "Check formula position: top-left corner for a two-variable table, top of result columns for a column-input table, or left of result rows for a row-input table",
                )
                .into());
            }
        };
        let (top, left, bottom, right) = out_rect;
        if u64::from(bottom - top + 1) * u64::from(right - left + 1) > 5000 {
            return Err(tr(
                "模拟运算表输出区域超过 5000 个单元格上限，请缩小选区范围",
                "Data table output exceeds the 5,000-cell limit. Please select a smaller range.",
            )
            .into());
        }
        if row_in.is_some() && row_in == col_in
            || [row_in, col_in]
                .into_iter()
                .flatten()
                .any(|(r, c)| r >= r1 && r <= r2 && c >= c1 && c <= c2)
        {
            return Err(tr(
                "行、列输入应为选区外的不同单元格",
                "Row and column input cells must be distinct cells outside the selection",
            )
            .into());
        }
        let a1 = |pos: Option<(u32, u32)>| pos.map(|(r, c)| cell_name(r, c)).unwrap_or_default();
        let table_formula = format!("=TABLE({},{})", a1(row_in), a1(col_in));
        let (or1, oc1, or2, oc2) = out_rect;
        let out_keys = sheetcore::undo::rect_keys(or1, oc1, or2, oc2);
        (mode, out_rect, si, out_keys, table_formula)
    };
    preflight_data_table_target(
        host,
        si,
        out_rect,
        &out_keys,
        tr("创建模拟运算表", "Create Data Table"),
    )?;
    let ctx = host.ctx_mut();
    let doc_uid = ctx.doc_uid;
    let wb_epoch = ctx.wb_epoch;
    let doc_gen = *ctx.doc_gen;
    let sheet_identity = ctx.wb.sheet(si).identity;
    let wb_bg = ctx.wb.clone_for_calc();
    let (tx, rx) = std::sync::mpsc::channel();
    ctx.calc.bg_data_table_rx = Some(rx);
    ctx.what_if.dtable_msg =
        tr("正在后台计算模拟运算表…", "Calculating Data Table in background...").into();
    *ctx.status = ctx.what_if.dtable_msg.clone();
    let wake = wake_ctx.clone();
    crate::bg_gate::spawn_named("cellan-small-dialogs-what-if-formula", move || {
        let _heap_guard = crate::recalc_sched::CollectThreadHeapGuard;
        let cells = sheetcore::formula::compute_data_table_snapshot(
            &wb_bg,
            si,
            out_rect,
            &table_formula,
        );
        let _ = tx.send(crate::doc_session::BgDataTableDone {
            doc_uid,
            wb_epoch,
            doc_gen,
            sheet_identity,
            si,
            mode,
            out_rect,
            cells,
        });
        wake.request_repaint();
    });
    Ok(DataTableOutcome::RunningBg)
}

/// 轮询后台模拟运算表计算结果：校验文档/工作表版本与写权限后经统一事务回填。
pub(crate) fn poll_bg_data_table<H: WhatIfFormulaHost>(host: &mut H) {
    let done_opt = {
        let ctx = host.ctx_mut();
        let Some(rx) = &ctx.calc.bg_data_table_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(done) => {
                ctx.calc.bg_data_table_rx = None;
                Some(done)
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                ctx.calc.bg_data_table_rx = None;
                None
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => return,
        }
    };
    let Some(done) = done_opt else { return };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let fresh = {
        let ctx = host.ctx_mut();
        let target_id = ctx.wb.sheets.get(done.si).map(|s| s.identity);
        done.doc_uid == ctx.doc_uid
            && done.wb_epoch == ctx.wb_epoch
            && done.doc_gen == *ctx.doc_gen
            && target_id == Some(done.sheet_identity)
            && *ctx.sheet_idx == done.si
    };
    if !fresh {
        let ctx = host.ctx_mut();
        let msg = tr(
            "工作簿或工作表已变更，已放弃过期的模拟运算表结果",
            "Workbook or sheet changed; discarded stale Data Table result",
        );
        ctx.what_if.dtable_msg = msg.into();
        *ctx.status = msg.into();
        return;
    }
    if host.is_editing() {
        let ctx = host.ctx_mut();
        let msg = tr(
            "正在编辑单元格，已放弃模拟运算表结果",
            "Cell editing in progress; discarded Data Table result",
        );
        ctx.what_if.dtable_msg = msg.into();
        *ctx.status = msg.into();
        return;
    }
    let n = done.cells.len();
    let changed = match host.execute_data_table_tx(done.si, done.out_rect, done.cells, "模拟运算表") {
        Ok(changed) => changed,
        Err(e) => {
            let ctx = host.ctx_mut();
            ctx.what_if.dtable_msg = e.clone();
            *ctx.status = e;
            return;
        }
    };
    let label = data_table_mode_label(done.mode);
    let ctx = host.ctx_mut();
    ctx.what_if.dtable_msg = if !changed {
        tr("模拟运算表结果未发生变化", "Data Table result is unchanged").into()
    } else if en {
        format!("{label}: populated {n} cells")
    } else {
        format!("{label}：已填 {n} 个结果")
    };
    *ctx.status = if !changed {
        tr("模拟运算表结果未发生变化", "Data Table result is unchanged").into()
    } else if en {
        format!("Data Table ({label}): populated {n} cells")
    } else {
        format!("模拟运算表（{label}）：已填 {n} 个结果")
    };
}

pub(crate) fn dtable_window<H: WhatIfFormulaHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, run) = {
        let ctx = host.ctx_mut();
        if !ctx.what_if.dtable_dlg {
            return;
        }
        let mut open = true;
        let mut run = false;
        let bg_running = ctx.calc.bg_data_table_rx.is_some();
        let lbl_w = if en { 130.0_f32 } else { 110.0_f32 };
        ui_kit::window(
            egui_ctx,
            tr("模拟运算表", "Data Table"),
            if en { 520.0_f32 } else { 480.0_f32 },
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("使用说明", "How It Works"));
                ui.add_space(4.0);
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(tr(
                            concat!(
                                "双变量：公式在选区左上角，首行是行输入值、首列是列输入值。\n",
                                "单变量（列）：公式在结果列上方，第一列是输入值。\n",
                                "单变量（行）：公式在结果行左侧，第一行是输入值。"
                            ),
                            concat!(
                                "Two-variable: formula in top-left corner; first row holds row inputs, first column holds column inputs.\n",
                                "One-variable (column): formulas above result columns; first column holds inputs.\n",
                                "One-variable (row): formulas left of result rows; first row holds inputs."
                            ),
                        ))
                        .size(11.0)
                        .color(pal.text_weak),
                    )
                    .wrap(),
                );
            });
            ui.add_space(8.0);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_section_title(ui, tr("输入单元格", "Input Cells"));
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("行输入单元格:", "Row input cell:")),
                    );
                    let r = ui_kit::singleline_edit(ui, &mut ctx.what_if.dtable_row, |te| {
                        te.desired_width(140.0)
                    });
                    ui_kit::autofocus(ui, &r);
                });
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [lbl_w, 20.0_f32],
                        egui::Label::new(tr("列输入单元格:", "Column input cell:")),
                    );
                    ui_kit::singleline_edit(ui, &mut ctx.what_if.dtable_col, |te| {
                        te.desired_width(140.0)
                    });
                });
            });
            if !ctx.what_if.dtable_msg.is_empty() {
                ui.add_space(8.0);
                ui_kit::state_banner(ui, ui_kit::StateKind::Info, &ctx.what_if.dtable_msg, "");
            }
            let (ok_c, cancel_c) = ui_kit::footer_ok_cancel(
                ui,
                tr("确定", "OK"),
                !bg_running,
                tr("取消", "Cancel"),
            );
            if ok_c {
                run = true;
            }
            if cancel_c {
                ctx.calc.bg_data_table_rx = None;
                ctx.what_if.dtable_dlg = false;
            }
        });
        (open, run)
    };
    if run {
        let (rin, cin) = {
            let ctx = host.ctx_mut();
            let rin = if ctx.what_if.dtable_row.trim().is_empty() {
                None
            } else {
                parse_addr(&ctx.what_if.dtable_row)
            };
            let cin = if ctx.what_if.dtable_col.trim().is_empty() {
                None
            } else {
                parse_addr(&ctx.what_if.dtable_col)
            };
            (rin, cin)
        };
        match data_table_run_with_ctx(host, Some(egui_ctx), rin, cin) {
            Ok(DataTableOutcome::Completed(label, n)) => {
                let ctx = host.ctx_mut();
                ctx.what_if.dtable_msg = if en {
                    format!("{label}: populated {n} cells")
                } else {
                    format!("{label}：已填 {n} 个结果")
                };
                ctx.wb.dirty = true;
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
                *ctx.status = if en {
                    format!("Data Table ({label}): populated {n} cells")
                } else {
                    format!("模拟运算表（{label}）：已填 {n} 个结果")
                };
            }
            Ok(DataTableOutcome::RunningBg) => {}
            Err(e) => host.ctx_mut().what_if.dtable_msg = e,
        }
    }
    if !open {
        let ctx = host.ctx_mut();
        ctx.calc.bg_data_table_rx = None;
        ctx.what_if.dtable_dlg = false;
    }
}

// ============================================================================
// 4. 公式求值、跨表追踪、名称管理器、监视窗口
// ============================================================================

/// 打开「公式求值」分步求值对话框。
pub(crate) fn open_evaluate_formula<H: WhatIfFormulaHost>(host: &mut H) {
    let tr = crate::i18n::pick;
    host.commit_edit();
    let ctx = host.ctx_mut();
    let (r, c) = *ctx.sel;
    let si = *ctx.sheet_idx;
    {
        if ctx.wb.is_formula_hidden(si, r, c) {
            *ctx.status = tr(
                "该单元格已设置为隐藏公式，工作表受保护时无法求值",
                "This cell has a hidden formula and cannot be evaluated while the sheet is protected",
            )
            .into();
            return;
        }
    }
    let Some(f) = ctx
        .wb
        .sheet(si)
        .get(r, c)
        .and_then(|cell| cell.formula.clone())
    else {
        *ctx.status = tr(
            "当前单元格不含公式，无法公式求值",
            "The active cell does not contain a formula",
        )
        .into();
        return;
    };
    let evaluator = sheetcore::formula::eval_steps::FormulaEvaluator::new(ctx.wb, si, r, c, &f);
    ctx.formula_dlg.eval_formula_dlg = Some(EvalFormulaDlg {
        sheet_idx: si,
        row: r,
        col: c,
        evaluator,
        finished_value: None,
    });
}

/// 跨表追踪定位弹窗：列出跨工作表引用/从属目标，点击直接切换工作表并选中。
pub(crate) fn draw_cross_trace_popup<H: WhatIfFormulaHost>(
    host: &mut H,
    egui_ctx: &egui::Context,
) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, jump) = {
        let ctx = host.ctx_mut();
        let Some((origin_rc, targets)) = ctx.analysis.cross_trace_popup.clone() else {
            return;
        };
        let mut open = true;
        let mut jump: Option<(usize, u32, u32, u32, u32)> = None;
        ui_kit::window(
            egui_ctx,
            tr("定位跨表追踪", "Go To Cross-Sheet Reference"),
            360.0,
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui_kit::dialog_section_title(ui, tr("跨表关联引用", "Cross-Sheet References"));
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(if en {
                    format!(
                        "References for {} (click to jump):",
                        cell_name(origin_rc.0, origin_rc.1)
                    )
                } else {
                    format!(
                        "单元格 {} 的跨表关联引用（点击跳转）：",
                        cell_name(origin_rc.0, origin_rc.1)
                    )
                })
                .size(11.0)
                .color(pal.text_weak),
            );
            ui.add_space(6.0);
            ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::style_list_scrollbar(ui);
                egui::ScrollArea::vertical()
                    .id_salt("cross_trace_scroll")
                    .max_height(220.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.visuals_mut().widgets = base_widgets;
                        for &(si, r1, c1, r2, c2) in &targets {
                            let sname = ctx
                                .wb
                                .sheets
                                .get(si)
                                .map(|s| s.name.as_str())
                                .unwrap_or("Sheet");
                            let addr = if r1 == r2 && c1 == c2 {
                                format!("{sname}!{}", cell_name(r1, c1))
                            } else {
                                format!("{sname}!{}:{}", cell_name(r1, c1), cell_name(r2, c2))
                            };
                            let item_w = ui.available_width().max(120.0);
                            if ui_kit::popup_item(ui, &addr, true, item_w).clicked() {
                                jump = Some((si, r1, c1, r2, c2));
                            }
                        }
                    });
            });
            if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                open = false;
            }
        });
        (open, jump)
    };
    if let Some((si, r1, c1, r2, c2)) = jump {
        let valid_sheet = si < host.ctx_mut().wb.sheets.len();
        if !valid_sheet {
            host.ctx_mut().analysis.cross_trace_popup = None;
        } else if host.rect_sel_blocked_on(si, (r1, c1), (r2, c2)) {
            host.block_selection();
        } else {
            let need_switch = {
                let ctx = host.ctx_mut();
                let cur_si = *ctx.sheet_idx;
                ctx.analysis.goto_history.push((ctx.wb.sheet(cur_si).identity, ctx.sel.0, ctx.sel.1));
                if ctx.analysis.goto_history.len() > 64 {
                    ctx.analysis.goto_history.remove(0);
                }
                si != cur_si
            };
            if !need_switch || host.switch_sheet_view(si) {
                if host.apply_selection_span((r1, c1), (r2, c2)) {
                    let ctx = host.ctx_mut();
                    ctx.view.extra_sel.clear();
                    ctx.analysis.cross_trace_popup = None;
                    host.ensure_visible();
                }
            }
        }
    } else if !open {
        host.ctx_mut().analysis.cross_trace_popup = None;
    }
}

fn tx_error_msg(err: sheetcore::tx::TxError) -> &'static str {
    if !crate::i18n::is_en() {
        return err.message();
    }
    use sheetcore::tx::TxError;
    match err {
        TxError::Conflict(_) => "Cell shift conflict",
        TxError::InvalidSheet => "Target worksheet is invalid",
        TxError::InvalidSheetName => "Invalid or duplicate worksheet name",
        TxError::CannotDeleteLastSheet => "At least one worksheet must remain",
        TxError::InvalidDefinedName => "Invalid defined name or index out of bounds",
        TxError::DuplicateDefinedName => "Name already exists",
        TxError::InvalidCellCoord => "Target cell coordinates out of bounds",
        TxError::CollabRejected => "Collaboration conflict or target cell is locked by another user",
        TxError::WriteBlocked => "Worksheet is protected or currently read-only",
        TxError::NoOp => "No changes made",
    }
}

/// 名称管理器：列出/新建/修改/删除定义名称。
pub(crate) fn name_manager_window<H: WhatIfFormulaHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (del, submit) = {
        let ctx = host.ctx_mut();
        if !ctx.formula_dlg.name_mgr {
            return;
        }
        let mut open = ctx.formula_dlg.name_mgr;
        let mut close = false;
        let mut del: Option<usize> = None;
        let mut start_edit: Option<usize> = None;
        let mut submit = false;
        // 等待用户再点一次确认的名称。窗口关闭或该名称不再存在时作废。
        let confirm_id = egui::Id::new("name_mgr_delete_confirm");
        let mut confirm = egui_ctx.data(|d| d.get_temp::<(String, Option<usize>)>(confirm_id));
        let rows: Vec<(usize, String, String, String)> = ctx
            .wb
            .names
            .iter()
            .enumerate()
            .filter(|(_, (name, sheet, _))| !ctx.wb.is_name_hidden(name, *sheet))
            .map(|(orig_idx, (name, sheet, refers))| {
                let scope = sheet
                    .and_then(|s| ctx.wb.sheets.get(s))
                    .map(|x| x.name.clone())
                    .unwrap_or_else(|| tr("工作簿", "Workbook").into());
                (orig_idx, name.clone(), refers.clone(), scope)
            })
            .collect();
        const ROW_H: f32 = 34.0;
        // 名称少时窗口紧凑，多时最多显示 10 行，其余在列表内滚动。
        let height = ui_kit::list_table_height(rows.len().clamp(3, 10), ROW_H) + 215.0;
        ui_kit::window(
            egui_ctx,
            tr("名称管理器", "Name Manager"),
            if en { 660.0_f32 } else { 620.0_f32 },
        )
        .open(&mut open)
        .resizable(true)
        .min_width(480.0)
        .default_size([if en { 660.0 } else { 620.0 }, height])
        .scrollable(false)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 0.0;
            let mut draw_list = |ui: &mut egui::Ui, list_h: f32| {
                if rows.is_empty() {
                    ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.set_height((list_h - 10.0).max(0.0));
                        ui.centered_and_justified(|ui| {
                            ui.label(
                                egui::RichText::new(tr(
                                    "当前工作簿尚无已定义名称。",
                                    "No defined names in this workbook yet.",
                                ))
                                .size(12.0)
                                .color(pal.text_weak),
                            );
                        });
                    });
                    return;
                }
                let cols = [
                    ui_kit::ListCol::Flex(tr("名称", "Name"), 1.0),
                    ui_kit::ListCol::Flex(tr("引用位置", "Refers To"), 1.5),
                    ui_kit::ListCol::Fixed(tr("范围", "Scope"), 84.0),
                    ui_kit::ListCol::Fixed("", if en { 150.0 } else { 130.0 }),
                ];
                ui_kit::list_table(ui, "name_mgr_rows", &cols, rows.len(), ROW_H, list_h, |ui, row, col| {
                    let (orig_idx, name, refers, scope) = &rows[row];
                    let text = match col {
                        0 => name,
                        1 => refers,
                        2 => scope,
                        _ => {
                            let key = (name.clone(), ctx.wb.names[*orig_idx].1);
                            if confirm.as_ref() == Some(&key) {
                                if ui_kit::compact_danger_solid_button(ui, tr("确认删除", "Delete"))
                                    .on_hover_text(tr(
                                        "使用该名称的公式会显示 #NAME?，可按 Ctrl+Z 撤销",
                                        "Formulas using this name will show #NAME?. Ctrl+Z undoes it",
                                    ))
                                    .clicked()
                                {
                                    del = Some(*orig_idx);
                                }
                                if ui_kit::compact_button(ui, tr("取消", "Cancel")).clicked() {
                                    confirm = None;
                                }
                            } else {
                                if ui_kit::compact_button(ui, tr("编辑", "Edit")).clicked() {
                                    start_edit = Some(*orig_idx);
                                    confirm = None;
                                }
                                if ui_kit::compact_danger_button(ui, tr("删除", "Delete")).clicked() {
                                    confirm = Some(key);
                                }
                            }
                            return;
                        }
                    };
                    let color = if col == 2 { pal.text_weak } else { pal.text };
                    ui.add(
                        egui::Label::new(egui::RichText::new(text).size(12.0).color(color)).truncate(),
                    );
                });
            };
            ui_kit::list_above(ui, "name_mgr", 96.0, &mut draw_list, |ui| {
            ui.add_space(8.0);
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 8.0;
                ui_kit::dialog_section_title(
                    ui,
                    if ctx.formula_dlg.name_edit_idx.is_some() {
                        tr("编辑定义名称", "Edit Defined Name")
                    } else {
                        tr("新建定义名称", "New Defined Name")
                    },
                );
                let avail_w = ui.available_width();
                let gap = ui.spacing().item_spacing.x;
                let name_w = (avail_w * 0.30_f32).clamp(96.0_f32, 150.0_f32);
                let label_overhead = if en { 104.0_f32 } else { 68.0_f32 };
                let ref_w = (avail_w - name_w - label_overhead - gap * 3.0_f32).max(110.0_f32);
                ui.horizontal(|ui| {
                    ui.label(tr("名称", "Name"));
                    let name_resp =
                        ui_kit::singleline_edit(ui, &mut ctx.formula_dlg.name_new, |te| {
                            te.desired_width(name_w)
                        });
                    ui_kit::autofocus(ui, &name_resp);
                    ui.label(tr("引用", "Refers to"));
                    ui_kit::singleline_edit(ui, &mut ctx.formula_dlg.name_refers, |te| {
                        te.desired_width(ref_w)
                    });
                });
                ui.horizontal(|ui| {
                    let local_label = ctx.formula_dlg.name_edit_idx
                        .and_then(|i| ctx.wb.names.get(i))
                        .and_then(|(_, scope, _)| *scope)
                        .and_then(|si| ctx.wb.sheets.get(si))
                        .map(|s| if en { format!("Only on {}", s.name) } else { format!("仅限工作表「{}」", s.name) })
                        .unwrap_or_else(|| tr("仅当前工作表", "Current sheet only").into());
                    ui.checkbox(&mut ctx.formula_dlg.name_scope_local, local_label);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ctx.formula_dlg.name_edit_idx.is_some()
                            && ui_kit::secondary_button(ui, tr("取消编辑", "Cancel Edit"))
                                .clicked()
                        {
                            ctx.formula_dlg.name_edit_idx = None;
                            ctx.formula_dlg.name_edit_origin = None;
                            ctx.formula_dlg.name_scope_local = false;
                            ctx.formula_dlg.name_new.clear();
                            ctx.formula_dlg.name_refers.clear();
                            ctx.formula_dlg.name_err.clear();
                        }
                        let save_lbl = if ctx.formula_dlg.name_edit_idx.is_some() {
                            tr("保存", "Save")
                        } else {
                            tr("新建", "New")
                        };
                        if ui_kit::primary_button(ui, save_lbl).clicked() {
                            submit = true;
                        }
                    });
                });
                ui.label(
                    egui::RichText::new(tr(
                        "引用写法：Sheet1!$A$1:$B$3，或常量 ={\"甲\";\"乙\"}",
                        "Syntax: Sheet1!$A$1:$B$3, or constant ={\"A\";\"B\"}",
                    ))
                    .size(11.0)
                    .color(pal.text_weak),
                );
            });
            if !ctx.formula_dlg.name_err.is_empty() {
                ui.add_space(8.0);
                ui_kit::state_banner(ui, ui_kit::StateKind::Error, &ctx.formula_dlg.name_err, "");
            }
            if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                close = true;
            }
            });
        });
        if !open || close || del.is_some() {
            confirm = None;
        }
        egui_ctx.data_mut(|d| match confirm {
            Some(key) => d.insert_temp(confirm_id, key),
            None => {
                d.remove_temp::<(String, Option<usize>)>(confirm_id);
            }
        });
        ctx.formula_dlg.name_mgr = open && !close;
        if let Some(i) = start_edit {
            let item = ctx.wb.names.get(i).cloned();
            if let Some((name, sheet, refers)) = item {
                ctx.formula_dlg.name_edit_origin = Some((
                    ctx.doc_uid,
                    name.clone(),
                    sheet.and_then(|si| ctx.wb.sheets.get(si)).map(|s| s.identity),
                    refers.clone(),
                ));
                ctx.formula_dlg.name_new = name;
                ctx.formula_dlg.name_refers = refers;
                ctx.formula_dlg.name_scope_local = sheet.is_some();
                ctx.formula_dlg.name_edit_idx = Some(i);
            }
        }
        (del, submit)
    };
    if let Some(i) = del {
        let focus = {
            let ctx = host.ctx_mut();
            (*ctx.sheet_idx, ctx.sel.0, ctx.sel.1)
        };
        let intent = sheetcore::tx::DefinedNameIntent::Remove { index: i };
        if host
            .submit_defined_name_intent(intent, tr("删除名称", "Delete name"), focus)
            .is_ok_and(|changed| changed)
        {
            let ctx = host.ctx_mut();
            // 正在编辑的条目按序号记录，删除后要跟着改，否则会保存到别的名称上。
            // 协作时删除要等主持人确认，届时序号才变，所以直接退出编辑。
            match ctx.formula_dlg.name_edit_idx {
                Some(edit) if edit == i || (ctx.has_net && edit > i) => {
                    ctx.formula_dlg.name_edit_idx = None;
                    ctx.formula_dlg.name_edit_origin = None;
                    ctx.formula_dlg.name_scope_local = false;
                    ctx.formula_dlg.name_new.clear();
                    ctx.formula_dlg.name_refers.clear();
                    ctx.formula_dlg.name_err.clear();
                }
                Some(edit) if edit > i => ctx.formula_dlg.name_edit_idx = Some(edit - 1),
                _ => {}
            }
            if !ctx.has_net {
                *ctx.status = tr("已删除名称", "Defined name deleted").into();
            }
        }
    }
    if submit {
        let (name, refers) = {
            let ctx = host.ctx_mut();
            (
                ctx.formula_dlg.name_new.trim().to_string(),
                ctx.formula_dlg.name_refers.trim().to_string(),
            )
        };
        let valid = host.valid_defined_name_and_refers(&name, &refers);
        if !valid {
            host.ctx_mut().formula_dlg.name_err = tr(
                "名称须以字母或下划线开头且不能为单元格地址；引用示例：Sheet1!$A$1:$B$3",
                "Name must start with a letter or underscore and not look like A1/R1C1; reference must be Sheet1!$A$1:$B$3, ={...}, or =SUM(...)",
            )
            .into();
        } else {
            let (intent, focus) = {
                let ctx = host.ctx_mut();
                let si = *ctx.sheet_idx;
                let edit_idx = ctx.formula_dlg.name_edit_idx;
                if let Some(i) = edit_idx && !ctx.wb.names.get(i).is_some_and(|(original, scope, formula)| {
                    ctx.formula_dlg.name_edit_origin.as_ref().is_some_and(|(doc, key, owner, prev)| {
                        *doc == ctx.doc_uid && key == original && prev == formula
                            && match scope {
                                Some(si) => ctx.wb.sheets.get(*si).is_some_and(|s| Some(s.identity) == *owner),
                                None => owner.is_none(),
                            }
                    })
                }) {
                    ctx.formula_dlg.name_err = tr("名称已失效，请重新选择", "Select the name again").into();
                    return;
                }
                let scope = ctx.formula_dlg.name_scope_local.then(|| {
                    edit_idx.and_then(|i| ctx.wb.names[i].1).unwrap_or(si)
                });
                let intent = match edit_idx {
                    Some(index) => sheetcore::tx::DefinedNameIntent::Update {
                        index,
                        name,
                        scope,
                        formula: refers,
                    },
                    None => sheetcore::tx::DefinedNameIntent::Define {
                        name,
                        scope,
                        formula: refers,
                    },
                };
                (intent, (si, ctx.sel.0, ctx.sel.1))
            };
            match host.submit_defined_name_intent(intent, tr("编辑名称", "Edit name"), focus) {
                Ok(changed) => {
                    let ctx = host.ctx_mut();
                    if changed || !ctx.has_net {
                        ctx.formula_dlg.name_edit_idx = None;
                        ctx.formula_dlg.name_edit_origin = None;
                        ctx.formula_dlg.name_scope_local = false;
                        ctx.formula_dlg.name_err.clear();
                        ctx.formula_dlg.name_new.clear();
                        ctx.formula_dlg.name_refers.clear();
                        if !ctx.has_net {
                            *ctx.status = tr("名称已保存", "Defined name saved").into();
                        }
                    } else {
                        ctx.formula_dlg.name_err = ctx.status.clone();
                    }
                }
                Err(sheetcore::tx::TxError::DuplicateDefinedName) => {
                    host.ctx_mut().formula_dlg.name_err =
                        tr("名称已存在", "Name already exists").into();
                }
                Err(err) => {
                    host.ctx_mut().formula_dlg.name_err = tx_error_msg(err).into();
                }
            }
        }
    }
}

/// 监视窗口缓存快照（避免非模态窗口打开时每帧扫描 40 万稠密网格坐标）。
#[derive(Clone)]
struct WatchWindowCache {
    key: (u64, u64, u64, u64, u64, u64, sheetcore::model::DateSystem, usize, bool),
    rows: std::sync::Arc<Vec<(u32, u32, String, String)>>,
    truncated: bool,
}

const WATCH_WINDOW_MAX_ROWS: usize = 500;

pub(crate) fn collect_watch_window_rows(
    sh: &sheetcore::Sheet,
    styles: &sheetcore::style::StyleTable,
    date_system: sheetcore::model::DateSystem,
) -> (Vec<(u32, u32, String, String)>, bool) {
    let mut coords: Vec<(u32, u32)> = Vec::new();
    let mut truncated = false;
    // 稀疏遍历公式单元格（`formula_cells()` 直接跳过纯数值/文本页），并按行优先顺序取前 500 条。
    for (cref, _) in sh.formula_cells() {
        coords.push((cref.row, cref.col));
        if coords.len() > WATCH_WINDOW_MAX_ROWS * 4 {
            truncated = true;
            break;
        }
    }
    coords.sort_unstable();
    if coords.len() > WATCH_WINDOW_MAX_ROWS {
        coords.truncate(WATCH_WINDOW_MAX_ROWS);
        truncated = true;
    }
    let mut out = Vec::with_capacity(coords.len());
    for (r, c) in coords {
        if let Some(cell) = sh.get_view(r, c)
            && let Some(f) = cell.formula()
        {
            let formula_display = if sh.is_formula_hidden(styles, r, c) {
                String::new()
            } else {
                f.to_owned()
            };
            out.push((
                r,
                c,
                formula_display,
                sheetcore::style::format_cell_value_display(
                    cell.value().as_ref(),
                    sh.style_of(r, c),
                    styles,
                    date_system,
                ),
            ));
        }
    }
    (out, truncated)
}

/// 监视窗口：列出当前表的公式单元格。
pub(crate) fn watch_window<H: WhatIfFormulaHost>(host: &mut H, egui_ctx: &egui::Context) {
    let tr = crate::i18n::pick;
    let (open, jump) = {
        let ctx = host.ctx_mut();
        if !ctx.formula_dlg.watch_open {
            return;
        }
        let mut open = true;
        let mut jump: Option<(u32, u32)> = None;
        let (rows, truncated): (std::sync::Arc<Vec<(u32, u32, String, String)>>, bool) = {
            let sh = ctx.wb.sheet(*ctx.sheet_idx);
            let cache_id = egui::Id::new("watch_window_rows_cache");
            let cache_key = (
                ctx.doc_uid,
                ctx.wb_epoch,
                sh.identity,
                sh.formula_revision(),
                sh.cell_revision(),
                sh.display_style_revision(),
                ctx.wb.date_system,
                ctx.wb.styles.len(),
                sh.protection.as_ref().is_some_and(|p| p.sheet),
            );
            if let Some(hit) = egui_ctx.data(|d| {
                d.get_temp::<WatchWindowCache>(cache_id)
                    .filter(|c| c.key == cache_key)
            }) {
                (hit.rows, hit.truncated)
            } else {
                let (built, truncated) =
                    collect_watch_window_rows(sh, &ctx.wb.styles, ctx.wb.date_system);
                let arc = std::sync::Arc::new(built);
                egui_ctx.data_mut(|d| {
                    d.insert_temp(
                        cache_id,
                        WatchWindowCache {
                            key: cache_key,
                            rows: arc.clone(),
                            truncated,
                        },
                    );
                });
                (arc, truncated)
            }
        };
        ui_kit::window(egui_ctx, tr("监视窗口", "Watch Window"), 560.0)
            .block_background(false)
            .open(&mut open)
            .resizable(true)
            .min_width(380.0)
            .default_size([560.0, 340.0])
            .default_pos(ui_kit::beside_grid_pos(egui_ctx, 560.0))
            .scrollable(false)
            .show(egui_ctx, |ui| {
                let pal = theme::palette();
                ui.spacing_mut().item_spacing.y = 0.0;
                let note = |ui: &mut egui::Ui, text: &str| {
                    ui.label(egui::RichText::new(text).size(12.0).color(pal.text_weak));
                };
                let list = |ui: &mut egui::Ui, list_h: f32| {
                    if rows.is_empty() {
                        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.set_height((list_h - 10.0).max(0.0));
                            ui.centered_and_justified(|ui| {
                                note(ui, tr(
                                    "当前表没有公式单元格。",
                                    "No formula cells on the current sheet.",
                                ));
                            });
                        });
                        return;
                    }
                    let cols = [
                        ui_kit::ListCol::Fixed(tr("单元格", "Cell"), 72.0),
                        ui_kit::ListCol::Flex(tr("公式", "Formula"), 2.0),
                        ui_kit::ListCol::Flex(tr("值", "Value"), 1.0),
                    ];
                    ui_kit::list_table(ui, "watch_rows", &cols, rows.len(), 24.0, list_h, |ui, row, col| {
                        let (r, c, f, v) = &rows[row];
                        match col {
                            0 => {
                                if ui_kit::list_link(ui, cell_name(*r, *c)).clicked() {
                                    jump = Some((*r, *c));
                                }
                            }
                            1 => {
                                let text = egui::RichText::new(f).monospace().size(11.0).color(pal.text);
                                ui.add(egui::Label::new(text).truncate());
                            }
                            _ => {
                                let text = egui::RichText::new(v).size(12.0).color(pal.text);
                                ui.add(egui::Label::new(text).truncate());
                            }
                        }
                    });
                };
                ui_kit::list_above(ui, "watch_window", 96.0, list, |ui| {
                    if truncated {
                        ui.add_space(8.0);
                        note(ui, tr(
                            "公式较多，仅列出前 500 个。",
                            "Too many formulas; only the first 500 are listed.",
                        ));
                    }
                    if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                        open = false;
                    }
                });
            });
        (open, jump)
    };
    if let Some((r, c)) = jump {
        if host.apply_selection_span((r, c), (r, c)) {
            host.ctx_mut().view.extra_sel.clear();
            host.ensure_visible();
        }
    }
    host.ctx_mut().formula_dlg.watch_open = open;
}

#[cfg(test)]
mod watch_window_perf_tests {
    use super::*;

    #[test]
    fn watch_window_collects_sparse_formulas_past_2000_and_caps_at_500() {
        let mut wb = Workbook::new_blank();
        wb.sheets.push(sheetcore::Sheet::new("Sheet1"));
        {
            let sh = wb.sheet_mut(0);
            for i in 0..600u32 {
                sh.set(
                    i * 10,
                    0,
                    sheetcore::Cell {
                        value: Value::Number(f64::from(i)),
                        formula: Some(format!("={i}+1").into()),
                    },
                );
            }
        }
        let (rows, truncated) =
            collect_watch_window_rows(wb.sheet(0), &wb.styles, wb.date_system);
        assert!(truncated);
        assert_eq!(rows.len(), WATCH_WINDOW_MAX_ROWS);
        assert_eq!(rows[0].0, 0);
        assert_eq!(rows[499].0, 4990);
    }
}

// ============================================================================
// 5. 跨表取数弹窗与 VBA 宏弹窗（纯 UI / 无宿主写入）
// ============================================================================

/// 跨表取数弹窗渲染结果。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkDialogOutcome {
    KeepOpen,
    Apply,
    Close,
}

/// 从另一张表取数弹窗纯 UI 渲染（调用方负责预检 `target.valid(...)` 与执行 `start_sheet_link`）。
pub(crate) fn draw_link_dialog(ctx: &egui::Context, text: &mut String) -> LinkDialogOutcome {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut apply = false;
    let mut cancel = false;
    let w = if en { 380.0_f32 } else { 360.0_f32 };
    ui_kit::window(ctx, tr("从另一张表取数", "Link from Another Sheet"), w)
        .collapsible(false)
        .resizable(false)
        .default_width(w)
        .open(&mut open)
        .show(ctx, |ui| {
            let pal = theme::palette();
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("来源区域", "Source Range"));
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(tr("格式：表名!A1:C10", "Format: SheetName!A1:C10"))
                        .size(11.0)
                        .color(pal.text_weak),
                );
                ui.add_space(6.0);
                let r = ui_kit::text_input(ui, text, tr("销售!A1:C100", "Sales!A1:C100"));
                ui_kit::autofocus(ui, &r);
            });
            let (ok_c, cancel_c) =
                ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
            if ok_c {
                apply = true;
            }
            if cancel_c {
                cancel = true;
            }
        });
    if apply {
        LinkDialogOutcome::Apply
    } else if open && !cancel {
        LinkDialogOutcome::KeepOpen
    } else {
        LinkDialogOutcome::Close
    }
}

/// 运行宏的输入框：若点击「运行」返回 `Some(macro_name)`（向后兼容无脏状态检查的调用/测试）。
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn macro_run_dialog(
    ctx: &egui::Context,
    macro_run_dlg: &mut Option<String>,
) -> Option<String> {
    macro_run_dialog_with_dirty(ctx, macro_run_dlg, false)
}

/// 运行宏的输入框：当工作簿存在未保存修改（`has_unsaved == true`）时给出明确提醒并拦截运行，
/// 避免本机 Excel 仅针对磁盘旧版本执行宏。
pub(crate) fn macro_run_dialog_with_dirty(
    ctx: &egui::Context,
    macro_run_dlg: &mut Option<String>,
    has_unsaved: bool,
) -> Option<String> {
    let mut text = macro_run_dlg.take()?;
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut apply = false;
    ui_kit::window(
        ctx,
        tr("用本机 Excel 执行宏", "Run Macro in Local Excel"),
        if en { 460.0_f32 } else { 420.0_f32 },
    )
    .collapsible(false)
    .resizable(false)
    .default_width(if en { 460.0_f32 } else { 420.0_f32 })
    .open(&mut open)
    .show(ctx, |ui| {
        let pal = theme::palette();
        ui_kit::state_banner(
            ui,
            ui_kit::StateKind::Warn,
            tr("安全提示", "Security Notice"),
            tr(
                "VBA 宏可访问本机文件与系统接口，请仅运行来自可信来源的工作簿宏。将调用本机 Microsoft Excel 在隔离副本中执行指定宏，完成后可在新标签页查看结果副本。",
                "VBA macros can access local files and system APIs. Only run macros from trusted workbooks. Runs the specified macro on an isolated copy using local Microsoft Excel; open the result copy in a new tab when finished.",
            ),
        );
        if has_unsaved {
            ui.add_space(8.0);
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Error,
                tr("当前有未保存修改", "Unsaved Changes"),
                tr(
                    "请先按 Ctrl+S 保存后再用 Excel 运行宏，以免在旧磁盘版本上执行。",
                    "Press Ctrl+S to save before running the macro in Excel so it does not run on an older copy on disk.",
                ),
            );
        }
        ui.add_space(8.0);
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::dialog_section_title(ui, tr("宏名称", "Macro Name"));
            ui.add_space(6.0);
            let edit_resp = ui_kit::text_input(ui, &mut text, "Module1.MyMacro");
            ui_kit::autofocus(ui, &edit_resp);
        });
        let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
            ui,
            tr("运行", "Run"),
            !has_unsaved && !text.trim().is_empty(),
            tr("取消", "Cancel"),
        );
        if ok_clicked {
            apply = true;
        }
        if cancel_clicked {
            open = false;
        }
    });
    if apply {
        return Some(text);
    }
    if open {
        *macro_run_dlg = Some(text);
    }
    None
}

/// 宏执行完成后的结果副本交互动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum MacroResultAction {
    OpenInNewTab(std::path::PathBuf),
    RevealFile(std::path::PathBuf),
}

/// 宏在隔离副本执行完成后的非破坏性结果弹窗：支持在新标签页直接查看结果副本或在资源管理器定位。
pub(crate) fn macro_result_dialog(
    ctx: &egui::Context,
    macro_result_dlg: &mut Option<(String, std::path::PathBuf)>,
) -> Option<MacroResultAction> {
    let Some((msg, path)) = macro_result_dlg.take() else {
        return None;
    };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut action = None;
    ui_kit::window(
        ctx,
        tr("宏执行结果（隔离副本）", "Macro Result (Isolated Copy)"),
        if en { 500.0_f32 } else { 440.0_f32 },
    )
    .collapsible(false)
    .resizable(false)
    .open(&mut open)
    .show(ctx, |ui| {
        let pal = theme::palette();
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui_kit::dialog_section_title(ui, tr("执行完成", "Completed"));
            ui.add_space(4.0);
            ui.add(
                egui::Label::new(egui::RichText::new(&msg).size(12.0).color(pal.text)).wrap(),
            );
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    egui::RichText::new(tr(
                        "说明：宏仅在隔离临时副本上运行，当前工作簿原文件未改动；如需查看或另存结果，可在新标签页打开该副本。",
                        "Note: The macro ran on an isolated temporary copy; the original workbook was not modified. Open the copy in a new tab to inspect or save the result.",
                    ))
                    .size(11.0)
                    .color(pal.text_weak),
                )
                .wrap(),
            );
        });
        let mut close_clicked = false;
        ui_kit::footer_split(
            ui,
            |ui| {
                if ui_kit::primary_button(
                    ui,
                    tr("在新标签页打开结果副本", "Open Result in New Tab"),
                )
                .clicked()
                {
                    action = Some(MacroResultAction::OpenInNewTab(path.clone()));
                    open = false;
                }
                if ui_kit::secondary_button(ui, tr("定位副本文件", "Reveal File")).clicked() {
                    action = Some(MacroResultAction::RevealFile(path.clone()));
                }
            },
            |ui| {
                if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                    close_clicked = true;
                }
            },
        );
        if close_clicked {
            open = false;
        }
    });
    if open {
        *macro_result_dlg = Some((msg, path));
    }
    action
}

/// 读宏代码并打开只读查看窗口。
pub(crate) fn open_macro_view(
    wb_path: Option<&Path>,
    macro_win: &mut Option<(Vec<sheetcore::vba_src::VbaModule>, usize)>,
    status: &mut String,
) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let Some(path) = wb_path else {
        *status = tr("请先保存工作簿", "Save the workbook first").into();
        return;
    };
    let Some(bytes) = sheetcore::vba::read_vba(path) else {
        *status = tr("当前工作簿不含 VBA 宏", "This file contains no VBA macros").into();
        return;
    };
    match sheetcore::vba_src::read_modules(&bytes) {
        Ok(mods) => {
            *status = if en {
                format!("Loaded {} macro module(s) (read-only)", mods.len())
            } else {
                format!("读到 {} 个宏模块（只读）", mods.len())
            };
            *macro_win = Some((mods, 0));
        }
        Err(e) => {
            *status = if en {
                format!("Failed to parse macros: {e:#}")
            } else {
                format!("解析宏失败：{e:#}")
            };
        }
    }
}

/// 宏代码只读查看窗口。
pub(crate) fn macro_window(
    ctx: &egui::Context,
    macro_win: &mut Option<(Vec<sheetcore::vba_src::VbaModule>, usize)>,
    status: &mut String,
) {
    let Some((mods, mut sel)) = macro_win.take() else {
        return;
    };
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    ui_kit::window(ctx, tr("宏代码（只读）", "Macro Code (Read-Only)"), 420.0)
        .open(&mut open)
        .default_size([720.0, 480.0])
        .show(ctx, |ui| {
            let pal = theme::palette();
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui_kit::dialog_section_title(ui, tr("VBA 模块", "VBA Modules"));
                ui.add_space(6.0);
                if mods.is_empty() {
                    ui.label(
                        egui::RichText::new(tr("没有可显示的模块", "No modules to display"))
                            .size(12.0)
                            .color(pal.text_weak),
                    );
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        for (i, m) in mods.iter().enumerate() {
                            let mod_lbl = if en {
                                format!("{} ({} lines)", m.name, m.lines)
                            } else {
                                format!("{}（{} 行）", m.name, m.lines)
                            };
                            if ui_kit::dialog_chip(ui, sel == i, &mod_lbl, false, 24.0, "")
                                .clicked()
                            {
                                sel = i;
                            }
                        }
                    });
                }
            });
            ui.add_space(8.0);
            let mut copy_mod: Option<(String, String)> = None;
            if let Some(m) = mods.get(sel) {
                let kind_disp = if en {
                    match m.kind.as_str() {
                        "模块" => "Module",
                        "类模块" => "Class Module",
                        "工作表/工作簿" => "Worksheet / Workbook",
                        "类" => "Class",
                        "窗体" => "UserForm",
                        other => other,
                    }
                } else {
                    m.kind.as_str()
                };
                ui_kit::dialog_section_title(ui, &format!("{} · {}", m.name, kind_disp));
                ui.add_space(4.0);
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let base_widgets = ui.visuals().widgets.clone();
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::both()
                        .id_salt("macro_code_scroll")
                        .auto_shrink([false, false])
                        .max_height(360.0)
                        .show(ui, |ui: &mut egui::Ui| {
                            ui.visuals_mut().widgets = base_widgets;
                            let mut text = m.source.clone();
                            ui_kit::multiline_edit(ui, &mut text, |te| {
                                te.code_editor().desired_width(f32::INFINITY)
                            });
                        });
                });
                copy_mod = Some((m.name.clone(), m.source.clone()));
            }
            ui_kit::footer_split(
                ui,
                |ui| {
                    if let Some((name, source)) = copy_mod {
                        if ui_kit::secondary_button(ui, tr("复制当前模块", "Copy Module"))
                            .clicked()
                        {
                            ctx.copy_text(source);
                            *status = if en {
                                format!("Copied {name}")
                            } else {
                                format!("已复制 {name}")
                            };
                        }
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                        open = false;
                    }
                },
            );
        });
    if open {
        *macro_win = Some((mods, sel));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockWhatIfHost {
        wb: Workbook,
        undo: sheetcore::undo::UndoStack,
        sheet_idx: usize,
        doc_uid: u64,
        wb_epoch: u64,
        doc_gen: u64,
        sel: (u32, u32),
        sel_end: (u32, u32),
        status: String,
        calc: DocCalcState,
        view: DocViewState,
        analysis: DocAnalysisState,
        formula_dlg: FormulaDialogsState,
        what_if: WhatIfDialogsState,
        adaptive_recalc_calls: usize,
        editing: bool,
        switch_sheet_ok: bool,
    }

    impl MockWhatIfHost {
        fn new() -> Self {
            Self {
                wb: Workbook::new_blank(),
                undo: sheetcore::undo::UndoStack::default(),
                sheet_idx: 0,
                doc_uid: 1,
                wb_epoch: 1,
                doc_gen: 0,
                sel: (0, 0),
                sel_end: (0, 0),
                status: String::new(),
                calc: DocCalcState::new_blank(),
                view: DocViewState::new_blank(),
                analysis: DocAnalysisState::default(),
                adaptive_recalc_calls: 0,
                editing: false,
                switch_sheet_ok: true,
                formula_dlg: FormulaDialogsState {
                    fn_wizard: None,
                    eval_formula_dlg: None,
                    name_mgr: false,
                    name_new: String::new(),
                    name_refers: String::new(),
                    name_edit_idx: None,
                    name_edit_origin: None,
                    name_scope_local: false,
                    name_err: String::new(),
                    watch_open: false,
                    error_dlg: false,
                    error_list: Vec::new(),
                    ec_options: false,
                    link_dlg: None,
                    link_err: String::new(),
                    xlink_dlg: false,
                    outline_set_dlg: false,
                },
                what_if: WhatIfDialogsState {
                    goal_dlg: false,
                    solver: None,
                    goal_target: String::new(),
                    goal_goal: String::new(),
                    goal_input: String::new(),
                    goal_msg: String::new(),
                    goal_preview: None,
                    scen_dlg: false,
                    scen_name: String::new(),
                    scen_comment: String::new(),
                    scen_range: String::new(),
                    scen_result: String::new(),
                    scen_msg: String::new(),
                    scen_sel: None,
                    dtable_dlg: false,
                    dtable_row: String::new(),
                    dtable_col: String::new(),
                    dtable_msg: String::new(),
                },
            }
        }
    }

    impl WhatIfFormulaHost for MockWhatIfHost {
        fn ctx_mut(&mut self) -> WhatIfFormulaCtx<'_> {
            WhatIfFormulaCtx {
                wb: &mut self.wb,
                undo: &mut self.undo,
                sheet_idx: &mut self.sheet_idx,
                doc_uid: self.doc_uid,
                wb_epoch: self.wb_epoch,
                doc_gen: &mut self.doc_gen,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                status: &mut self.status,
                calc: &mut self.calc,
                view: &mut self.view,
                analysis: &mut self.analysis,
                formula_dlg: &mut self.formula_dlg,
                what_if: &mut self.what_if,
                has_net: false,
                room_lost: false,
            }
        }
        fn sel_rect(&self) -> (u32, u32, u32, u32) {
            (
                self.sel.0.min(self.sel_end.0),
                self.sel.1.min(self.sel_end.1),
                self.sel.0.max(self.sel_end.0),
                self.sel.1.max(self.sel_end.1),
            )
        }
        fn cell_in_any_pivot(&self, _sheet: usize, _r: u32, _c: u32) -> bool {
            false
        }
        fn is_editing(&self) -> bool {
            self.editing
        }
        fn commit_edit(&mut self) {}
        fn write_preflight(&mut self, _keys: &[(u32, u32)], _label: &str) -> bool {
            true
        }
        fn write_preflight_on(&mut self, _sheet: usize, _keys: &[(u32, u32)], _label: &str) -> bool {
            true
        }
        fn write_preflight_op(
            &mut self,
            _keys: &[(u32, u32)],
            _label: &str,
            _op: sheetcore::protection::ProtOp,
        ) -> bool {
            true
        }
        fn commit_goal_seek_value(
            &mut self,
            sheet: usize,
            r: u32,
            c: u32,
            val: f64,
            _label: &str,
        ) -> Result<bool, String> {
            let live_deps = if self.calc.deps_built {
                self.calc.deps.clone()
            } else {
                Arc::new(sheetcore::formula::deps::Deps::build(&self.wb))
            };
            poke_cell(&mut self.wb, sheet, &live_deps, r, c, val);
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            Ok(true)
        }
        fn rect_sel_blocked_on(&self, _sheet: usize, _a: (u32, u32), _b: (u32, u32)) -> bool {
            false
        }
        fn apply_selection_span(&mut self, anchor: (u32, u32), target: (u32, u32)) -> bool {
            self.sel = anchor;
            self.sel_end = target;
            true
        }
        fn block_selection(&mut self) {}
        fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
            sheetcore::undo::capture(self.wb.sheet(self.sheet_idx), self.sheet_idx, keys)
        }
        fn record_deltas(&mut self, _label: &str, deltas: Vec<sheetcore::undo::CellDelta>) {
            if !deltas.is_empty() {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
            }
        }
        fn recalc_and_broadcast(&mut self, _keys: &[(usize, u32, u32)]) {}
        fn recalc_all_and_deps_adaptive(&mut self) {
            self.adaptive_recalc_calls += 1;
        }
        fn broadcast_cells(&mut self, _keys: &[(usize, u32, u32)]) {}
        fn switch_sheet_view(&mut self, idx: usize) -> bool {
            if !self.switch_sheet_ok {
                return false;
            }
            self.sheet_idx = idx;
            true
        }
        fn ensure_visible(&mut self) {}
        fn valid_defined_name_and_refers(&self, name: &str, refers: &str) -> bool {
            !name.is_empty() && !refers.is_empty()
        }
        fn submit_defined_name_intent(
            &mut self,
            _intent: sheetcore::tx::DefinedNameIntent,
            _label: &str,
            _focus: (usize, u32, u32),
        ) -> Result<bool, sheetcore::tx::TxError> {
            Ok(true)
        }
        fn can_change_sheets(&mut self) -> bool {
            true
        }
        fn append_sheet_tab(
            &mut self,
            sheet: sheetcore::model::Sheet,
            _label: &str,
            _focus: (usize, u32, u32),
        ) -> Result<bool, String> {
            let idx = self.wb.sheets.len();
            if !sheetcore::sheet_ops::insert_sheet(&mut self.wb, idx, sheet) {
                return Err("新建摘要表失败".into());
            }
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            Ok(true)
        }
        fn commit_peer_eq_meta(
            &mut self,
            sheet: usize,
            _label: &str,
            kind: sheetcore::sync::SheetMetaKind,
        ) -> Result<bool, String> {
            self.wb
                .sheet_meta_admission(sheet, &kind)
                .map_err(|e| e.to_owned())?;
            let needs_recalc = self.wb.meta_kind_needs_recalc(&kind);
            let changed = self.wb.apply_local_sheet_meta(sheet, &kind).is_some();
            if changed {
                self.doc_gen = self.doc_gen.wrapping_add(1);
                if needs_recalc {
                    self.adaptive_recalc_calls += 1;
                }
            }
            Ok(changed)
        }
        fn apply_tx_effects(&mut self, _label: &str, effects: &sheetcore::tx::TxEffects) {
            if matches!(effects.recalc, sheetcore::tx::RecalcScope::Full) {
                self.adaptive_recalc_calls += 1;
                if self.wb.calc_manual {
                    self.calc.deps_built = false;
                }
            }
        }
        fn fresh_deps_for_worker(&mut self) -> Option<Arc<sheetcore::formula::deps::Deps>> {
            (self.calc.deps_built && self.calc.pending_dep_updates.is_empty())
                .then(|| Arc::clone(&self.calc.deps))
        }
        fn execute_data_table_tx(
            &mut self,
            sheet: usize,
            out_rect: (u32, u32, u32, u32),
            cells: Vec<((u32, u32), Cell)>,
            label: &str,
        ) -> Result<bool, String> {
            let (or1, oc1, _, _) = out_rect;
            match sheetcore::tx::WorkbookTx::execute_with_label(
                &mut self.wb,
                sheetcore::tx::TxIntent::DataTable {
                    sheet,
                    out_rect,
                    cells,
                },
                Some(label.to_owned()),
                (sheet, or1, oc1),
            ) {
                Ok(commit) => {
                    let effects = commit.effects.clone();
                    self.undo.push_tx(commit);
                    self.wb.dirty = true;
                    self.doc_gen = self.doc_gen.wrapping_add(1);
                    self.apply_tx_effects(label, &effects);
                    Ok(true)
                }
                Err(sheetcore::tx::TxError::NoOp) => Ok(false),
                Err(e) => Err(format!("{e:?}")),
            }
        }
    }

    #[test]
    fn scenario_comment_preserves_saved_inputs_until_explicit_recapture() {
        let _env = crate::test_env::TestEnv::new("scenario-update");
        let mut sh = sheetcore::Sheet::new("Budget");
        sh.set(0, 0, Cell { value: Value::Number(13.0), formula: None });
        let original = scenario_for_save(&sh, "Plan", "first", "A1", false).unwrap();
        sh.scenarios.push(original.clone());
        sh.set(0, 0, Cell { value: Value::Number(22.0), formula: None });
        sh.set(1, 2, Cell { value: Value::Number(58.0), formula: None });
        let saved = scenario_for_save(&sh, "Plan", "second", "C2", false).unwrap();
        assert_eq!(saved.comment, "second");
        assert_eq!(saved.cells, original.cells);
        assert_eq!(scenario_for_save(&sh, "Plan", "", "C2", true).unwrap().cells,
            vec![((1, 2), "58".into())]);
        let spaced = scenario_for_save(&sh, "Plan ", "spaced", "C2", false).unwrap();
        sh.scenarios.push(spaced.clone());
        let exact = scenario_name(&sh.scenarios, "Plan ");
        assert_eq!(exact, "Plan ");
        assert_eq!(scenario_for_save(&sh, exact, "edit", "A1", false).unwrap().cells, spaced.cells);
        assert_eq!(scenario_name(&sh.scenarios, " New "), "New");
    }

    #[test]
    fn goal_seek_solves_linear_formula_without_sheet_app() {
        let mut host = MockWhatIfHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*3+4".into()),
            },
        );
        sheetcore::formula::recalc_all(&mut host.wb);
        host.calc.deps = Arc::new(sheetcore::formula::deps::Deps::build(&host.wb));
        host.calc.deps_built = true;

        let sol = goal_seek_run(&mut host, 0, 1, 25.0, 0, 0).expect("goal seek should converge");
        assert!((sol - 7.0).abs() < 1e-6, "expected 7.0, got {sol}");
        let got = cell_num(&host.wb, 0, 0, 1).expect("target cell numeric");
        assert!((got - 25.0).abs() < 1e-6, "expected ~25.0, got {got}");
    }

    #[test]
    fn parse_addr_and_parse_rect_handle_absolute_and_ranges() {
        assert_eq!(parse_addr("$B$3"), Some((2, 1)));
        assert_eq!(parse_rect("A1:C3"), Some((0, 0, 2, 2)));
        assert_eq!(parse_rect("D4"), Some((3, 3, 3, 3)));
        assert_eq!(parse_rect("  "), None);
    }

    #[test]
    fn headless_render_what_if_and_macro_dialogs() {
        let mut host = MockWhatIfHost::new();
        host.what_if.goal_dlg = true;
        host.what_if.scen_dlg = true;
        host.what_if.dtable_dlg = true;
        host.formula_dlg.name_mgr = true;
        host.formula_dlg.watch_open = true;
        let mut link_text = "Sheet1!A1:B2".to_string();
        let mut macro_run = Some("Module1.Test".to_string());
        let mut macro_win = Some((Vec::new(), 0usize));
        let mut status = String::new();
        let ctx = egui::Context::default();
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            goal_window(&mut host, ctx);
            scenario_window(&mut host, ctx);
            dtable_window(&mut host, ctx);
            name_manager_window(&mut host, ctx);
            watch_window(&mut host, ctx);
            let outcome = draw_link_dialog(ctx, &mut link_text);
            assert_eq!(outcome, LinkDialogOutcome::KeepOpen);
            assert!(macro_run_dialog(ctx, &mut macro_run).is_none());
            macro_window(ctx, &mut macro_win, &mut status);
        });
    }

    #[test]
    fn macro_run_dialog_warns_when_dirty_and_result_dialog_offers_actions() {
        fn collect_texts(shapes: &[egui::epaint::Shape], out: &mut Vec<String>) {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) => out.push(ts.galley.job.text.clone()),
                    egui::epaint::Shape::Vec(inner) => collect_texts(inner, out),
                    _ => {}
                }
            }
        }
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            ..Default::default()
        };
        let mut macro_run = Some("Module1.Test".to_string());
        let mut out = None;
        for _ in 0..3 {
            out = Some(ctx.run(raw.clone(), |ctx| {
                assert!(macro_run_dialog_with_dirty(ctx, &mut macro_run, true).is_none());
            }));
        }
        let mut texts = Vec::new();
        for cs in &out.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts);
        }
        let joined = texts.join("\n");
        assert!(joined.contains("当前有未保存修改"), "{joined}");

        let mut res_dlg = Some((
            "宏 Module1.Test 已在隔离副本上执行完毕".to_string(),
            std::path::PathBuf::from("C:\\temp\\sc_macro_run_1.xlsm"),
        ));
        let mut out2 = None;
        for _ in 0..3 {
            out2 = Some(ctx.run(raw.clone(), |ctx| {
                assert!(macro_result_dialog(ctx, &mut res_dlg).is_none());
            }));
        }
        let mut texts2 = Vec::new();
        for cs in &out2.unwrap().shapes {
            collect_texts(std::slice::from_ref(&cs.shape), &mut texts2);
        }
        let joined2 = texts2.join("\n");
        assert!(joined2.contains("在新标签页打开结果副本"), "{joined2}");
        assert!(joined2.contains("定位副本文件"), "{joined2}");
    }

    #[test]
    fn goal_seek_bg_defers_deps_build_off_ui_thread_and_converges() {
        fn find_text_center(shapes: &[egui::epaint::Shape], needle: &str) -> Option<egui::Pos2> {
            for s in shapes {
                match s {
                    egui::epaint::Shape::Text(ts) if ts.galley.job.text.trim() == needle => {
                        return Some(ts.visual_bounding_rect().center());
                    }
                    egui::epaint::Shape::Vec(inner) => {
                        if let Some(p) = find_text_center(inner, needle) {
                            return Some(p);
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        let mut host = MockWhatIfHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(2.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*3+4".into()),
            },
        );
        for r in 10..2_030u32 {
            host.wb.sheet_mut(0).set(
                r,
                4,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        sheetcore::formula::recalc_all(&mut host.wb);
        // Simulate large workbook whose Deps has NOT been built yet
        host.calc.deps_built = false;
        host.calc.deps = Arc::new(sheetcore::formula::deps::Deps::empty());
        host.what_if.goal_dlg = true;
        host.what_if.goal_target = "B1".into();
        host.what_if.goal_goal = "25".into();
        host.what_if.goal_input = "A1".into();

        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1024.0, 768.0));
        let mut solve_btn = None;
        for _ in 0..3 {
            let out = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                },
                |ctx| goal_window(&mut host, ctx),
            );
            for cs in &out.shapes {
                if let Some(p) = find_text_center(std::slice::from_ref(&cs.shape), "求解")
                    .or_else(|| find_text_center(std::slice::from_ref(&cs.shape), "Solve"))
                {
                    solve_btn = Some(p);
                }
            }
        }
        let pos = solve_btn.expect("Solve button must be rendered");
        // Click Solve button in Goal Seek dialog
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: true,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| goal_window(&mut host, ctx),
        );
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed: false,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            },
            |ctx| goal_window(&mut host, ctx),
        );
        // UI thread must NOT have built or installed Deps synchronously before spawn
        assert!(!host.calc.deps_built);
        let rx = host
            .calc
            .bg_goal_seek_rx
            .take()
            .expect("bg goal seek channel");
        let done = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("bg goal seek finished");
        assert_eq!(done.basis.doc_uid, host.doc_uid);
        assert_eq!(done.basis.wb_epoch, host.wb_epoch);
        assert_eq!(done.basis.doc_gen, host.doc_gen);
        assert_eq!(done.basis.sheet_identity, host.wb.sheet(0).identity);
        let sol = done.res.expect("converged");
        assert!((sol - 7.0).abs() < 1e-6, "expected 7.0, got {sol}");
    }

    #[test]
    fn scenario_summary_reuses_deps_and_offloads_large_workbook_with_stale_guard() {
        let mut host = MockWhatIfHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(10.0),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*2+5".into()),
            },
        );
        sheetcore::formula::recalc_all(&mut host.wb);
        host.calc.deps = Arc::new(sheetcore::formula::deps::Deps::build(&host.wb));
        host.calc.deps_built = true;
        let sc1 = sheetcore::scenarios::capture(host.wb.sheet(0), "基准", "", (0, 0, 0, 0)).unwrap();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Number(30.0),
                formula: None,
            },
        );
        let sc2 = sheetcore::scenarios::capture(host.wb.sheet(0), "乐观", "", (0, 0, 0, 0)).unwrap();
        host.wb.sheet_mut(0).scenarios = vec![sc1, sc2];

        // 1. Small workbook: synchronous summary reuses existing deps via fork_isolated()
        let name = build_scenario_summary(&mut host, "B1").expect("sync summary");
        assert!(host.calc.bg_scenario_summary_rx.is_none());
        let sum_sh = host
            .wb
            .sheets
            .iter()
            .find(|s| s.name == name)
            .expect("summary sheet");
        assert_eq!(sum_sh.value(2, 2), Value::Number(25.0));
        assert_eq!(sum_sh.value(3, 2), Value::Number(65.0));

        // 2. Large workbook (> 2,000 cells): offloads to background thread and creates sheet on poll
        host.sheet_idx = 0;
        for r in 10..2_030u32 {
            host.wb.sheet_mut(0).set(
                r,
                5,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        let ctx = egui::Context::default();
        let out = build_scenario_summary_with_ctx(&mut host, Some(&ctx), "B1").expect("bg dispatch");
        assert_eq!(out, ScenarioSummaryOutcome::RunningBg);
        assert!(host.calc.bg_scenario_summary_rx.is_some());
        let before_cnt = host.wb.sheets.len();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.calc.bg_scenario_summary_rx.is_some() {
            poll_bg_scenario_summary(&mut host);
            assert!(std::time::Instant::now() < deadline, "bg scenario summary timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(host.wb.sheets.len(), before_cnt + 1);
        let bg_sh = host.wb.sheets.last().unwrap();
        assert_eq!(bg_sh.value(2, 2), Value::Number(25.0));
        assert_eq!(bg_sh.value(3, 2), Value::Number(65.0));

        // 3. Stale doc_gen discards background result without creating a duplicate sheet
        host.sheet_idx = 0;
        let out2 = build_scenario_summary_with_ctx(&mut host, Some(&ctx), "B1").expect("bg dispatch 2");
        assert_eq!(out2, ScenarioSummaryOutcome::RunningBg);
        let sheets_before_stale = host.wb.sheets.len();
        host.doc_gen = host.doc_gen.wrapping_add(1);
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.calc.bg_scenario_summary_rx.is_some() {
            poll_bg_scenario_summary(&mut host);
            assert!(std::time::Instant::now() < deadline2);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(host.wb.sheets.len(), sheets_before_stale);
        assert!(host.what_if.scen_msg.contains("过期"), "msg={}", host.what_if.scen_msg);

        // 4. Non-empty pending_dep_updates forces fresh deps rebuild instead of reusing stale graph
        host.sheet_idx = 0;
        host.wb.sheet_mut(0).set(
            0,
            1,
            Cell {
                value: Value::Empty,
                formula: Some("=A1*10+1".into()),
            },
        );
        host.calc.deps_built = true;
        host.calc.pending_dep_updates.push((0, 0, 1));
        assert!(
            host.fresh_deps_for_worker().is_none(),
            "stale deps with pending_dep_updates must not be reused"
        );
        let name_fresh = build_scenario_summary(&mut host, "B1").expect("sync summary with pending deps");
        let fresh_sh = host
            .wb
            .sheets
            .iter()
            .find(|s| s.name == name_fresh)
            .expect("fresh summary sheet");
        assert_eq!(fresh_sh.value(2, 2), Value::Number(101.0));
        assert_eq!(fresh_sh.value(3, 2), Value::Number(301.0));
    }

    #[test]
    fn data_table_uses_adaptive_recalc_and_offloads_large_workbook_with_stale_guard() {
        let mut host = MockWhatIfHost::new();
        // Column-input 1D data table:
        // A1 = 10 (col input), B1 = =A1*3 (model)
        // Table in C1:D3: D1 = =B1, C2 = 5, C3 = 20 -> D2 = 15, D3 = 60
        {
            let sh = host.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3".into()) });
            sh.set(0, 3, Cell { value: Value::Empty, formula: Some("=B1".into()) });
            sh.set(1, 2, Cell { value: Value::Number(5.0), formula: None });
            sh.set(2, 2, Cell { value: Value::Number(20.0), formula: None });
        }
        sheetcore::formula::recalc_all(&mut host.wb);
        host.sel = (0, 2);
        host.sel_end = (2, 3);

        // 1. Small workbook: sync compute, delegates deps rebuild to adaptive scheduler (no sync Deps::build_after_recalc)
        let (_lbl, count) = data_table_run(&mut host, None, Some((0, 0))).expect("sync data table");
        assert_eq!(count, 2);
        assert_eq!(host.adaptive_recalc_calls, 1, "must delegate to adaptive recalc via apply_tx_effects");
        assert_eq!(host.wb.sheet(0).value(1, 3), Value::Number(15.0));
        assert_eq!(host.wb.sheet(0).value(2, 3), Value::Number(60.0));
        assert!(host.wb.sheet(0).arrays.contains(&(sheetcore::model::CellRef::new(1, 3), (1, 3, 2, 3))));

        // 2. Large workbook (> 2,000 cells): offloads eval_data_tables_in_workbook to background thread
        for r in 10..2_030u32 {
            host.wb.sheet_mut(0).set(
                r,
                6,
                Cell {
                    value: Value::Number(r as f64),
                    formula: None,
                },
            );
        }
        // Reset output cells & arrays & change input C2=7, C3=11; verify atomic 1-step undo/redo & calc_manual
        host.wb.sheet_mut(0).set(1, 2, Cell { value: Value::Number(7.0), formula: None });
        host.wb.sheet_mut(0).set(2, 2, Cell { value: Value::Number(11.0), formula: None });
        host.wb.sheet_mut(0).remove(1, 3);
        host.wb.sheet_mut(0).remove(2, 3);
        host.wb.sheet_mut(0).arrays.clear();
        host.wb.calc_manual = true;
        host.calc.deps_built = true;
        let ctx = egui::Context::default();
        let out = data_table_run_with_ctx(&mut host, Some(&ctx), None, Some((0, 0)))
            .expect("bg data table dispatch");
        assert_eq!(out, DataTableOutcome::RunningBg);
        assert!(host.calc.bg_data_table_rx.is_some());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.calc.bg_data_table_rx.is_some() {
            poll_bg_data_table(&mut host);
            assert!(std::time::Instant::now() < deadline, "bg data table timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(host.wb.sheet(0).value(1, 3), Value::Number(21.0));
        assert_eq!(host.wb.sheet(0).value(2, 3), Value::Number(33.0));
        assert!(host.wb.sheet(0).arrays.contains(&(sheetcore::model::CellRef::new(1, 3), (1, 3, 2, 3))));
        assert_eq!(host.adaptive_recalc_calls, 2);
        assert!(
            !host.calc.deps_built,
            "manual calc mode must invalidate deps_built on background Data Table commit"
        );
        // Single Ctrl+Z must atomically revert BOTH {=TABLE(...)} cells and sheet.arrays
        let undone = host
            .undo
            .undo(&mut host.wb.sheets, |_, _, _, _| true)
            .expect("single-step undo of bg data table");
        assert!(!undone.touched.is_empty());
        assert_eq!(host.wb.sheet(0).value(1, 3), Value::Empty);
        assert_eq!(host.wb.sheet(0).value(2, 3), Value::Empty);
        assert!(host.wb.sheet(0).arrays.is_empty(), "single undo must also restore sheet.arrays");
        // Single Ctrl+Y must atomically restore BOTH cells and sheet.arrays
        let redone = host
            .undo
            .redo(&mut host.wb.sheets, |_, _, _, _| true)
            .expect("single-step redo of bg data table");
        assert!(!redone.touched.is_empty());
        assert_eq!(host.wb.sheet(0).value(1, 3), Value::Number(21.0));
        assert_eq!(host.wb.sheet(0).value(2, 3), Value::Number(33.0));
        assert!(host.wb.sheet(0).arrays.contains(&(sheetcore::model::CellRef::new(1, 3), (1, 3, 2, 3))));
        host.wb.calc_manual = false;

        // 3. Stale doc_gen discards background data table result without overwriting newer cells
        host.wb.sheet_mut(0).set(1, 2, Cell { value: Value::Number(9.0), formula: None });
        let out2 = data_table_run_with_ctx(&mut host, Some(&ctx), None, Some((0, 0)))
            .expect("bg data table dispatch 2");
        assert_eq!(out2, DataTableOutcome::RunningBg);
        host.doc_gen = host.doc_gen.wrapping_add(1);
        let deadline2 = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while host.calc.bg_data_table_rx.is_some() {
            poll_bg_data_table(&mut host);
            assert!(std::time::Instant::now() < deadline2);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(host.wb.sheet(0).value(1, 3), Value::Number(21.0), "stale result must not overwrite");
        assert!(host.what_if.dtable_msg.contains("过期"), "msg={}", host.what_if.dtable_msg);

        // 4. Parking / compacting transient buffers clears all 4 interactive background channels
        let (_t1, r1) = std::sync::mpsc::channel();
        let (_t2, r2) = std::sync::mpsc::channel();
        let (_t3, r3) = std::sync::mpsc::channel();
        let (_t4, r4) = std::sync::mpsc::channel();
        host.calc.bg_goal_seek_rx = Some(r1);
        host.calc.bg_consolidate_rx = Some(r2);
        host.calc.bg_scenario_summary_rx = Some(r3);
        host.calc.bg_data_table_rx = Some(r4);
        host.calc.compact_transient_buffers();
        assert!(host.calc.bg_goal_seek_rx.is_none());
        assert!(host.calc.bg_consolidate_rx.is_none());
        assert!(host.calc.bg_scenario_summary_rx.is_none());
        assert!(host.calc.bg_data_table_rx.is_none());
    }

    #[test]
    fn goal_seek_async_commit_skips_while_cell_editor_active() {
        let _env = crate::test_env::TestEnv::new("goal-seek-editing-guard");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(1.0), formula: None });
            sh.set(
                0,
                1,
                Cell {
                    value: Value::Empty,
                    formula: Some("=A1*3+2".into()),
                },
            );
        }
        sheetcore::formula::recalc_all(&mut app.wb);
        app.wb.dirty = false;
        let gen0 = app.doc_gen;
        let undo0 = app.undo.depth();
        let sheet_id = app.wb.sheet(0).identity;

        // Simulate user opening an inline cell editor while background Goal Seek finishes.
        app.sel = (0, 0);
        app.begin_edit(Some("99".into()));
        assert!(app.editing.is_some());

        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(crate::doc_session::BgGoalSeekDone {
            basis: crate::doc_session::GoalSeekBasis {
                doc_uid: app.doc_uid,
                wb_epoch: app.workspace.wb_epoch,
                doc_gen: gen0,
                sheet_identity: sheet_id,
                si: 0,
                vr: 0,
                vc: 0,
                parameters: app.dialogs.what_if.goal_parameters().map(str::to_owned),
            },
            res: Ok(7.0),
        })
        .expect("send bg goal seek done");
        app.doc.calc.bg_goal_seek_rx = Some(rx);

        app.poll_async_ui_jobs();

        assert!(app.doc.calc.bg_goal_seek_rx.is_none(), "completed rx must be drained");
        assert!(app.editing.is_some(), "active cell editor must remain intact");
        assert_eq!(app.editing.as_ref().unwrap().buf, "99");
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(1.0), "variable cell must not mutate while editing");
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(5.0), "target cell must not mutate while editing");
        assert_eq!(app.doc_gen, gen0, "doc_gen must not advance");
        assert_eq!(app.undo.depth(), undo0, "undo stack must remain untouched");
        assert!(!app.wb.dirty, "dirty flag must remain untouched");
        assert!(
            app.dialogs.what_if.goal_msg.contains("正在编辑"),
            "goal_msg={}",
            app.dialogs.what_if.goal_msg
        );

        // Once editing is cancelled, a fresh async Goal Seek completion commits normally.
        app.editing = None;
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(crate::doc_session::BgGoalSeekDone {
            basis: crate::doc_session::GoalSeekBasis {
                doc_uid: app.doc_uid,
                wb_epoch: app.workspace.wb_epoch,
                doc_gen: gen0,
                sheet_identity: sheet_id,
                si: 0,
                vr: 0,
                vc: 0,
                parameters: app.dialogs.what_if.goal_parameters().map(str::to_owned),
            },
            res: Ok(7.0),
        })
        .expect("send bg goal seek done 2");
        app.doc.calc.bg_goal_seek_rx = Some(rx2);

        app.poll_async_ui_jobs();

        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(7.0));
        assert_eq!(app.wb.sheet(0).value(0, 1), Value::Number(23.0));
        assert_eq!(app.undo.depth().0, undo0.0 + 1);
        assert!(app.wb.dirty);
    }

    #[test]
    fn async_consolidate_scenario_and_data_table_respect_cell_editing_and_sheet_switch_guards() {
        let _env = crate::test_env::TestEnv::new("async-what-if-editing-guards");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(10.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(20.0), formula: None });
        }
        app.wb.dirty = false;
        let gen0 = app.doc_gen;
        let undo0 = app.undo.depth();
        let sheet_id = app.wb.sheet(0).identity;
        let sheet_count0 = app.wb.sheets.len();

        // Open Consolidate dialog and enter active inline cell editing.
        app.dialogs.data.cs_dlg = Some(crate::ConsDlg {
            funcs: sheetcore::consolidate::ConsFn::Sum,
            sources: String::new(),
            row_labels: false,
            col_labels: false,
            msg: String::new(),
            ext_load: None,
        });
        app.sel = (2, 2);
        app.sel_end = (2, 2);
        app.begin_edit(Some("draft-value".into()));
        assert!(app.editing.is_some());

        // 1) Async Consolidate completion while editing must discard without mutating cells/undo/dialog.
        let (tx_cs, rx_cs) = std::sync::mpsc::channel();
        tx_cs
            .send(crate::doc_session::BgConsolidateDone {
                doc_uid: app.doc_uid,
                wb_epoch: app.workspace.wb_epoch,
                doc_gen: gen0,
                sheet_identity: sheet_id,
                at: (0, 0),
                func: sheetcore::consolidate::ConsFn::Sum,
                sources: String::new(),
                row_labels: false,
                col_labels: false,
                result: Ok(sheetcore::consolidate::ConsPlan {
                    report: sheetcore::consolidate::ConsReport { rows: 1, cols: 1 },
                    writes: vec![(
                        (0, 0),
                        Cell { value: Value::Number(999.0), formula: None },
                    )],
                }),
            })
            .expect("send bg consolidate");
        app.doc.calc.bg_consolidate_rx = Some(rx_cs);

        // 2) Async Scenario Summary completion while editing must discard without appending a sheet.
        let (tx_sc, rx_sc) = std::sync::mpsc::channel();
        tx_sc
            .send(crate::doc_session::BgScenarioSummaryDone {
                doc_uid: app.doc_uid,
                wb_epoch: app.workspace.wb_epoch,
                doc_gen: gen0,
                sheet_identity: sheet_id,
                focus: (0, 0, 0),
                keys: vec![(0, 0)],
                result_cells: vec![(0, 1)],
                scenarios: vec![{
                    let mut sc = sheetcore::scenarios::Scenario::new("乐观");
                    sc.cells = vec![((0, 0), "30".into())];
                    sc
                }],
                rows: vec![vec![Value::Number(20.0), Value::Number(60.0)]],
            })
            .expect("send bg scenario summary");
        app.doc.calc.bg_scenario_summary_rx = Some(rx_sc);

        // 3) Async Data Table completion while editing must discard without mutating cells/arrays.
        let (tx_dt, rx_dt) = std::sync::mpsc::channel();
        tx_dt
            .send(crate::doc_session::BgDataTableDone {
                doc_uid: app.doc_uid,
                wb_epoch: app.workspace.wb_epoch,
                doc_gen: gen0,
                sheet_identity: sheet_id,
                si: 0,
                mode: "单变量（列）",
                out_rect: (1, 1, 1, 1),
                cells: vec![(
                    (1, 1),
                    Cell { value: Value::Number(777.0), formula: Some("{=TABLE(,A1)}".into()) },
                )],
            })
            .expect("send bg data table");
        app.doc.calc.bg_data_table_rx = Some(rx_dt);

        app.poll_async_ui_jobs();

        assert!(app.doc.calc.bg_consolidate_rx.is_none());
        assert!(app.doc.calc.bg_scenario_summary_rx.is_none());
        assert!(app.doc.calc.bg_data_table_rx.is_none());
        assert!(app.editing.is_some(), "active editor must remain intact");
        assert_eq!(app.editing.as_ref().unwrap().buf, "draft-value");
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(10.0), "consolidate must not write while editing");
        assert_eq!(app.wb.sheet(0).value(1, 1), Value::Empty, "data table must not write while editing");
        assert!(app.wb.sheet(0).arrays.is_empty(), "data table must not register array while editing");
        assert_eq!(app.wb.sheets.len(), sheet_count0, "scenario summary must not append sheet while editing");
        assert_eq!(app.doc_gen, gen0, "doc_gen must not advance while editing");
        assert_eq!(app.undo.depth(), undo0, "undo stack must remain untouched while editing");
        assert!(!app.wb.dirty, "dirty flag must remain untouched while editing");
        assert!(
            app.dialogs.data.cs_dlg.as_ref().is_some_and(|d| d.msg.contains("正在编辑")),
            "cs_dlg must stay open with editing-guard message"
        );
        assert!(
            app.dialogs.what_if.scen_msg.contains("正在编辑")
                || app.dialogs.what_if.scen_msg.contains("editing"),
            "scen_msg={}",
            app.dialogs.what_if.scen_msg
        );
        assert!(
            app.dialogs.what_if.dtable_msg.contains("正在编辑")
                || app.dialogs.what_if.dtable_msg.contains("editing"),
            "dtable_msg={}",
            app.dialogs.what_if.dtable_msg
        );

        // Once editing ends, fresh async Consolidate commits normally.
        app.editing = None;
        let (tx_cs2, rx_cs2) = std::sync::mpsc::channel();
        tx_cs2
            .send(crate::doc_session::BgConsolidateDone {
                doc_uid: app.doc_uid,
                wb_epoch: app.workspace.wb_epoch,
                doc_gen: gen0,
                sheet_identity: sheet_id,
                at: (0, 0),
                func: sheetcore::consolidate::ConsFn::Sum,
                sources: String::new(),
                row_labels: false,
                col_labels: false,
                result: Ok(sheetcore::consolidate::ConsPlan {
                    report: sheetcore::consolidate::ConsReport { rows: 1, cols: 1 },
                    writes: vec![(
                        (0, 0),
                        Cell { value: Value::Number(999.0), formula: None },
                    )],
                }),
            })
            .expect("send bg consolidate 2");
        app.doc.calc.bg_consolidate_rx = Some(rx_cs2);
        app.poll_async_ui_jobs();
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Number(999.0));
        assert!(app.dialogs.data.cs_dlg.is_none());
        assert_eq!(app.undo.depth().0, undo0.0 + 1);

        // 4) commit_scenario_summary_sheet must not clobber selection if switch_sheet_view returns false.
        let mut host = MockWhatIfHost::new();
        host.sel = (4, 3);
        host.sel_end = (6, 5);
        host.switch_sheet_ok = false;
        let mut scen = sheetcore::scenarios::Scenario::new("基准");
        scen.cells = vec![((0, 0), "1".into())];
        commit_scenario_summary_sheet(
            &mut host,
            (0, 0, 0),
            &[(0, 0)],
            &[(0, 1)],
            &[scen],
            &[vec![Value::Number(1.0), Value::Number(2.0)]],
        )
        .expect("commit summary sheet");
        assert_eq!(host.sheet_idx, 0, "sheet_idx unchanged when switch_sheet_view refuses");
        assert_eq!(host.sel, (4, 3), "sel must not be reset when switch_sheet_view returns false");
        assert_eq!(host.sel_end, (6, 5), "sel_end must not be reset when switch_sheet_view returns false");
    }

    #[test]
    fn data_table_run_rejects_merges_hidden_rows_and_partial_cse_arrays() {
        let mut host = MockWhatIfHost::new();
        {
            let sh = host.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(2.0), formula: None }); // A1 col input
            sh.set(2, 1, Cell { value: Value::Number(10.0), formula: None }); // B3:B4 inputs
            sh.set(3, 1, Cell { value: Value::Number(20.0), formula: None });
            sh.set(1, 2, Cell { value: Value::Empty, formula: Some("=A1*3".into()) }); // C2 formula
        }
        host.sel = (2, 1);
        host.sel_end = (3, 2); // out_rect = (2, 2, 3, 2)

        // 1) Merge overlap -> rejected with zero mutation.
        host.wb.sheet_mut(0).merges.push((2, 2, 2, 3));
        assert!(data_table_run(&mut host, None, Some((0, 0))).is_err());
        assert!(host.wb.sheet(0).arrays.is_empty());
        host.wb.sheet_mut(0).merges.clear();

        // 2) Filter-hidden row overlap -> rejected with zero mutation.
        host.wb.sheet_mut(0).hidden_rows.insert(3);
        assert!(data_table_run(&mut host, None, Some((0, 0))).is_err());
        assert!(host.wb.sheet(0).arrays.is_empty());
        host.wb.sheet_mut(0).hidden_rows.clear();

        // 3) Partial CSE array overlap -> rejected with zero mutation.
        host.wb
            .sheet_mut(0)
            .arrays
            .push((sheetcore::model::CellRef::new(2, 2), (2, 2, 3, 3)));
        assert!(data_table_run(&mut host, None, Some((0, 0))).is_err());
        assert_eq!(host.wb.sheet(0).arrays.len(), 1);
        assert_eq!(host.wb.sheet(0).formula_of(2, 2), None);
        host.wb.sheet_mut(0).arrays.clear();

        // 4) Clean target succeeds.
        let (_, count) = data_table_run(&mut host, None, Some((0, 0))).expect("clean data table");
        assert_eq!(count, 2);
        assert_eq!(host.wb.sheet(0).arrays.len(), 1);
    }

    #[test]
    fn c6_goal_seek_enforces_protection_and_isolates_preview_from_live_wb() {
        let _env = crate::test_env::TestEnv::new("c6-goal-seek-protection");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(2.0), formula: None }); // A1
            sh.set(0, 1, Cell { value: Value::Empty, formula: Some("=A1*3+4".into()) }); // B1
        }
        app.recalc_all_and_deps_adaptive();
        app.wb.dirty = false;

        // Protect sheet with A1 locked (default style has locked = true).
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
        assert!(
            goal_seek_run(&mut *app, 0, 1, 25.0, 0, 0).is_err(),
            "goal_seek_run must reject locked changing cell on protected sheet"
        );
        assert_eq!(cell_num(&app.wb, 0, 0, 0), Some(2.0));
        assert_eq!(cell_num(&app.wb, 0, 0, 1), Some(10.0));
        assert!(!app.wb.dirty);

        // Helper to click a button in `goal_window`.
        let click_goal_btn = |app: &mut crate::SheetApp, label: &str| {
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
                match shape {
                    egui::Shape::Text(t) => {
                        out.push((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5));
                    }
                    egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                    _ => {}
                }
            }
            let run = |app: &mut crate::SheetApp, events: Vec<egui::Event>| {
                let raw = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1024.0, 768.0),
                    )),
                    events,
                    ..Default::default()
                };
                let out = ctx.run(raw, |c| goal_window(app, c));
                let mut seen = Vec::new();
                out.shapes.iter().for_each(|s| walk(&s.shape, &mut seen));
                seen
            };
            let _ = run(app, vec![]);
            let seen = run(app, vec![]);
            let pos = seen
                .iter()
                .rfind(|(t, _)| t == label)
                .unwrap_or_else(|| panic!("button `{label}` not found in {seen:?}"))
                .1;
            let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = run(
                    app,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
        };

        let solve_lbl = crate::i18n::pick("求解", "Solve");
        let accept_lbl = crate::i18n::pick("接受结果", "Accept");

        // 1) Locked changing cell in goal_window: Solve rejects with zero live mutation.
        app.dialogs.what_if.goal_dlg = true;
        app.dialogs.what_if.goal_target = "B1".into();
        app.dialogs.what_if.goal_goal = "25".into();
        app.dialogs.what_if.goal_input = "A1".into();
        click_goal_btn(&mut app, solve_lbl);
        assert!(app.dialogs.what_if.goal_preview.is_none());
        assert_eq!(cell_num(&app.wb, 0, 0, 0), Some(2.0));
        assert!(!app.wb.dirty);

        // 2) Unlock A1: Solve produces preview WITHOUT mutating live workbook!
        let unlocked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        app.wb.sheet_mut(0).set_style(0, 0, unlocked_sid);
        click_goal_btn(&mut app, solve_lbl);
        let prev = app
            .dialogs
            .what_if
            .goal_preview
            .as_ref()
            .expect("unlocked changing cell should yield goal_preview");
        assert!((prev.1 - 7.0).abs() < 1e-6);
        assert_eq!(
            cell_num(&app.wb, 0, 0, 0),
            Some(2.0),
            "trial iterations must run on isolated clone without mutating live A1 before Accept"
        );
        assert_eq!(cell_num(&app.wb, 0, 0, 1), Some(10.0));

        // 3) Re-lock A1 mid-preview: clicking Accept must reject without mutating live A1!
        app.wb.sheet_mut(0).set_style(0, 0, 0);
        click_goal_btn(&mut app, accept_lbl);
        assert_eq!(cell_num(&app.wb, 0, 0, 0), Some(2.0));
        assert!(!app.wb.dirty);

        // 4) Unlock A1 again, Solve and Accept -> commits atomically with Undo!
        app.wb.sheet_mut(0).set_style(0, 0, unlocked_sid);
        click_goal_btn(&mut app, solve_lbl);
        assert!(app.dialogs.what_if.goal_preview.is_some());
        click_goal_btn(&mut app, accept_lbl);
        assert!(!app.dialogs.what_if.goal_dlg);
        assert!((cell_num(&app.wb, 0, 0, 0).unwrap() - 7.0).abs() < 1e-6);
        assert!((cell_num(&app.wb, 0, 0, 1).unwrap() - 25.0).abs() < 1e-6);
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.apply_undo(false));
        assert!((cell_num(&app.wb, 0, 0, 0).unwrap() - 2.0).abs() < 1e-6);
    }

    #[test]
    fn h9_watch_window_redacts_hidden_formulas_and_m3_guards_jumps() {
        let _env = crate::test_env::TestEnv::new("h9-watch-and-m3-jumps");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let hidden_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            hidden: true,
            ..Default::default()
        });
        let unlocked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Number(5.0), formula: None });
            sh.set(0, 1, Cell { value: Value::Number(10.0), formula: Some("=A1*2".into()) });
            sh.set_style(0, 1, hidden_sid);
            sh.set(1, 1, Cell { value: Value::Number(15.0), formula: Some("=A1+10".into()) });
            sh.set_style(2, 2, unlocked_sid);
            let mut prot = sheetcore::protection::SheetProtection::default();
            prot.perms.select_locked = false;
            sh.protection = Some(prot);
        }

        // H9(b): Watch Window blanks formula column for hidden formula while showing cached value & visible formula.
        let (rows, _) = collect_watch_window_rows(app.wb.sheet(0), &app.wb.styles, app.wb.date_system);
        assert_eq!(rows.len(), 2);
        assert_eq!((rows[0].0, rows[0].1, rows[0].2.as_str(), rows[0].3.as_str()), (0, 1, "", "10"));
        assert_eq!((rows[1].0, rows[1].1, rows[1].2.as_str(), rows[1].3.as_str()), (1, 1, "=A1+10", "15"));

        // M3: cross-sheet trace jump and watch jump respect `select_locked == false`.
        app.sel = (2, 2);
        app.sel_end = (2, 2);
        assert!(app.rect_sel_blocked_on(0, (0, 1), (0, 1)));
        assert!(!app.apply_selection_span((0, 1), (0, 1), false));
        assert_eq!(app.sel, (2, 2), "selection must stay on unlocked C3");

        // Unprotecting restores formula text in Watch Window.
        app.wb.sheet_mut(0).protection = None;
        let (rows2, _) = collect_watch_window_rows(app.wb.sheet(0), &app.wb.styles, app.wb.date_system);
        assert_eq!(rows2[0].2, "=A1*2");
    }
}
