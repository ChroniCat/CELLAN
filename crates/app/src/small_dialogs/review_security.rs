//! 审阅、校对、繁简转换、错误检查、保护、辅助功能与修订弹窗（零 `SheetApp` 耦合）：
//! - 简繁转换与差异预览 (`zh_preview_scan`, `zh_apply_preview`, `zh_preview_window`, `zh_convert`)
//! - 拼写 / 排版校对检查与修正 (`proof_rescan`, `open_proof`, `proof_window`, `proof_fix_cells`, `proof_apply_fix`)
//! - 公式与文本型数字错误检查、网格浮标与选项 (`scan_issues`, `open_error_check`, `error_window`, `issue_at_cell`, `convert_selection_text_to_numbers`, `convert_text_cells_to_numbers`, `draw_error_badge`, `ec_options_window`)
//! - 工作表 / 工作簿保护对话框 (`protect_dialog`)
//! - 辅助功能检查器 (`a11y_scan`, `a11y_window`)
//! - 编辑与防篡改记录窗口及单条撤回 (`revision_panel`, `revert_revision`)

use crate::app_state::{FormulaDialogsState, RenderCacheState, ReviewDialogsState, SecurityDialogsState};
use crate::error_opts::ErrorCheckOptions;
use crate::{debug_flags, theme, ui_kit, ui_prefs};
use eframe::egui::{self, Align2, Key, Sense, Stroke, Vec2};
use sheetcore::model::{cell_name, Cell, Value, Workbook};
use std::time::Instant;

/// 短生命周期窄状态视图（保留 `wb` 原始字段名，与 M1 裸写棘轮 1:1 对齐）。
pub(crate) struct ReviewSecurityCtx<'a> {
    pub(crate) wb: &'a mut Workbook,
    pub(crate) sheet_idx: &'a mut usize,
    pub(crate) doc_uid: u64,
    pub(crate) doc_gen: &'a mut u64,
    pub(crate) sel: &'a mut (u32, u32),
    pub(crate) sel_end: &'a mut (u32, u32),
    pub(crate) status: &'a mut String,
    pub(crate) review: &'a mut ReviewDialogsState,
    pub(crate) formula_dlg: &'a mut FormulaDialogsState,
    pub(crate) security: &'a mut SecurityDialogsState,
    pub(crate) ec: &'a mut ErrorCheckOptions,
    pub(crate) prefs: &'a mut ui_prefs::UiPrefs,
    pub(crate) caches: &'a mut RenderCacheState,
    pub(crate) error_badge_open: &'a mut bool,
    pub(crate) last_edit: &'a mut Option<Instant>,
    pub(crate) range_grants: &'a mut Vec<(u64, u64, sheetcore::protection::ProtectedRange)>,
    pub(crate) rev: &'a [sheetcore::revision::Entry],
}

/// 审阅与安全弹窗窄接口宿主（所有写后钩子均在释放 `ctx_mut()` 后调用）。
pub(crate) trait ReviewSecurityHost {
    fn ctx_mut(&mut self) -> ReviewSecurityCtx<'_>;
    fn sel_rect(&self) -> (u32, u32, u32, u32);
    fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)>;
    fn visible_rects_for_filter(&self, rects: &[(u32, u32, u32, u32)]) -> Vec<(u32, u32, u32, u32)>;
    fn trim_error_whitespace(&mut self) -> bool;
    fn focus_error_cell(&mut self, row: u32, col: u32);
    fn edit_blocked(&mut self) -> bool;
    fn edit_blocked_non_lock(&mut self) -> bool;
    fn write_preflight(&mut self, keys: &[(u32, u32)], label: &str) -> bool;
    fn write_preflight_on(&mut self, sheet: usize, keys: &[(u32, u32)], label: &str) -> bool;
    fn write_preflight_on_op(
        &mut self,
        sheet: usize,
        keys: &[(u32, u32)],
        label: &str,
        op: sheetcore::protection::ProtOp,
    ) -> bool;
    fn is_cell_locked_on(&self, sheet: usize, r: u32, c: u32) -> bool;
    fn sel_blocked_on(&self, sheet: usize, r: u32, c: u32) -> bool;
    fn block_selection(&mut self);
    fn execute_sheet_batches(
        &mut self,
        batches: Vec<sheetcore::tx::CellBatchIntent>,
        label: &str,
        focus: (usize, u32, u32),
    ) -> Result<bool, String>;
    fn keys_overlap_any_pivot(&self, sheet: usize, keys: &[(u32, u32)]) -> bool;
    fn cell_in_any_pivot(&self, sheet: usize, r: u32, c: u32) -> bool;
    fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta>;
    fn txn_end(&mut self, label: &str, before: Vec<sheetcore::undo::CellDelta>);
    fn broadcast_style(&mut self, sheet: usize, items: Vec<(u32, u32, sheetcore::style::CellStyle)>);
    fn recalc_and_broadcast(&mut self, keys: &[(usize, u32, u32)]);
    fn fast_recalc_cells(&mut self, keys: &[(usize, u32, u32)]);
    fn ensure_visible(&mut self);
    fn switch_sheet_view(&mut self, idx: usize) -> bool;
    fn range_edit_allowed(
        &self,
        identity: u64,
        pr: &sheetcore::protection::ProtectedRange,
    ) -> bool;
    fn draw_unified_audit_panel(
        &mut self,
        ui: &mut egui::Ui,
        jump: &mut Option<(String, u32, u32)>,
        revert: &mut Option<(usize, sheetcore::revision::RevisionKey)>,
    );
    fn finish_revision_revert(&mut self);
    fn commit_peer_eq_meta(
        &mut self,
        sheet: usize,
        label: &str,
        kind: sheetcore::sync::SheetMetaKind,
    ) -> Result<bool, String>;
    fn request_protected_range_unlock(
        &mut self,
        sheet: usize,
        title: &str,
        password: &str,
    ) -> Result<bool, String>;
}

// ============================================================================
// 1. 中文简繁转换与差异预览
// ============================================================================

fn review_selection<H: ReviewSecurityHost>(host: &H) -> Vec<(u32, u32, u32, u32)> {
    let mut rects = host.visible_rects_for_filter(&host.sel_rects());
    rects.sort_unstable();
    rects.dedup();
    rects
}

// 仅枚举所选区域内实际存在的常量文本。重叠片段出现多次只消费一次。
fn selected_text_keys<H: ReviewSecurityHost>(host: &mut H) -> Option<Vec<(u32, u32)>> {
    let rects = review_selection(host);
    let ctx = host.ctx_mut();
    let sheet = ctx.wb.sheet(*ctx.sheet_idx);
    let mut keys = std::collections::BTreeSet::new();
    for rect in rects {
        for (p, cell) in sheet.iter_rect(rect) {
            if cell.formula.is_none() && matches!(&cell.value, Value::Text(_)) {
                keys.insert((p.row, p.col));
                if keys.len() > 200_000 {
                    *ctx.status = crate::i18n::pick(
                        "选区内文本过多，请缩小范围后再试",
                        "Too many text cells. Select a smaller range.",
                    )
                    .into();
                    return None;
                }
            }
        }
    }
    Some(keys.into_iter().collect())
}

/// 算一遍简转繁的差异（不动数据），供预览对话框显示。
pub(crate) fn zh_preview_scan<H: ReviewSecurityHost>(host: &mut H) {
    let selected = if host.ctx_mut().review.zh_preview_all_sheets {
        Vec::new()
    } else {
        let Some(keys) = selected_text_keys(host) else {
            host.ctx_mut().review.zh_preview.clear();
            return;
        };
        keys
    };
    let ctx = host.ctx_mut();
    let v = ctx.review.zh_preview_variant;
    let mut rows = Vec::new();
    let scan_sheet = |wb: &Workbook,
                      si: usize,
                      r1: u32,
                      c1: u32,
                      r2: u32,
                      c2: u32,
                      out: &mut Vec<(usize, u32, u32, String, String)>| {
        let sh = wb.sheet(si);
        for (pos, cell) in sh.iter_rect((r1, c1, r2, c2)) {
            if cell.formula.is_some() {
                continue;
            }
            let Value::Text(t) = &cell.value else { continue };
            let new = sheetcore::zhconv::to_traditional_with(t, v);
            if new.as_str() != t.as_ref() {
                if out.len() >= 200_000 {
                    return false;
                }
                out.push((si, pos.row, pos.col, t.to_string(), new));
            }
        }
        true
    };
    if ctx.review.zh_preview_all_sheets {
        let only = ctx.review.zh_preview_sheet;
        for si in 0..ctx.wb.sheets.len() {
            if only.is_some_and(|index| index != si) {
                continue;
            }
            if let Some((r1, c1, r2, c2)) = ctx.wb.sheet(si).used_bounds()
                && !scan_sheet(ctx.wb, si, r1, c1, r2, c2, &mut rows)
            {
                ctx.review.zh_preview.clear();
                *ctx.status = crate::i18n::pick(
                    "需转换的文本超过 20 万格，请缩小范围后再试",
                    "More than 200,000 cells would change. Select a smaller range.",
                ).into();
                return;
            }
        }
    } else {
        for (r, c) in selected {
            scan_sheet(ctx.wb, *ctx.sheet_idx, r, c, r, c, &mut rows);
        }
    }
    ctx.review.zh_preview = rows;
}

/// 按预览列表逐条写入（跨表按工作表分组预检锁定/保护与透视表重叠，经统一多表事务原子提交）。
pub(crate) fn zh_apply_preview<H: ReviewSecurityHost>(host: &mut H) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if host.edit_blocked() {
        return;
    }
    let label = tr("简转繁", "Simplified to Traditional");
    let (by_sheet, focus) = {
        let ctx = host.ctx_mut();
        if ctx.review.zh_preview.is_empty() {
            return;
        }
        let v = ctx.review.zh_preview_variant;
        let cur = *ctx.sheet_idx;
        let cur_sel = *ctx.sel;
        let mut by_sheet: std::collections::BTreeMap<usize, Vec<sheetcore::tx::CellWrite>> =
            std::collections::BTreeMap::new();
        for &(si, r, c, ref old, _) in &ctx.review.zh_preview {
            if si >= ctx.wb.sheets.len() {
                continue;
            }
            let sh = ctx.wb.sheet(si);
            let Some(cell) = sh.get(r, c) else { continue };
            if cell.formula.is_some() {
                continue;
            }
            let Value::Text(t) = &cell.value else {
                continue;
            };
            if t.as_ref() != old.as_str() {
                continue;
            }
            let new = sheetcore::zhconv::to_traditional_with(t.as_ref(), v);
            if new.as_str() == t.as_ref() {
                continue;
            }
            by_sheet
                .entry(si)
                .or_default()
                .push(sheetcore::tx::CellWrite::cell(
                    r,
                    c,
                    Cell {
                        value: Value::Text(new.into()),
                        formula: None,
                    },
                ));
        }
        (by_sheet, (cur, cur_sel.0, cur_sel.1))
    };
    if by_sheet.is_empty() {
        host.ctx_mut().review.zh_preview_dlg = false;
        return;
    }
    // 原子跨表预检：任一目标工作表存在透视表重叠或保护/锁定冲突时拒绝全部修改，确保零副作用。
    for (&si, writes) in &by_sheet {
        let mut coords: Vec<(u32, u32)> = writes.iter().map(|w| (w.row, w.col)).collect();
        coords.sort_unstable();
        coords.dedup();
        if host.keys_overlap_any_pivot(si, &coords) {
            *host.ctx_mut().status = tr(
                "不能对数据透视表区域执行简繁转换",
                "Cannot run Chinese conversion on a PivotTable range",
            )
            .into();
            return;
        }
        if !host.write_preflight_on(si, &coords, label) {
            return;
        }
    }
    let touched_len = by_sheet.len();
    let n: usize = by_sheet.values().map(Vec::len).sum();
    let batches: Vec<sheetcore::tx::CellBatchIntent> = by_sheet
        .into_iter()
        .map(|(si, writes)| sheetcore::tx::CellBatchIntent::new(si, writes))
        .collect();
    match host.execute_sheet_batches(batches, label, focus) {
        Ok(_) => {
            let ctx = host.ctx_mut();
            *ctx.status = if en {
                format!("Simplified to Traditional: {n} cells ({touched_len} sheets)")
            } else {
                format!("简转繁：{n} 个单元格（{touched_len} 张表）")
            };
            ctx.review.zh_preview_dlg = false;
        }
        Err(err) => {
            if !err.is_empty() {
                *host.ctx_mut().status = err;
            }
        }
    }
}

pub(crate) fn zh_preview_window<H: ReviewSecurityHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, apply, variant_changed) = {
        let ctx = host.ctx_mut();
        if !ctx.review.zh_preview_dlg {
            return;
        }
        let mut open = true;
        let mut apply = false;
        let mut variant_changed = false;
        ui_kit::window(
            egui_ctx,
            tr("简转繁预览", "Chinese Conversion Preview"),
            if en { 700.0_f32 } else { 660.0_f32 },
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(ui, tr("转换范围与目标", "Scope & Target"));
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .checkbox(
                            &mut ctx.review.zh_preview_all_sheets,
                            tr("所有工作表", "All sheets"),
                        )
                        .changed()
                    {
                        ctx.review.zh_preview_sheet = None;
                        variant_changed = true;
                    }
                    if ctx.review.zh_preview_all_sheets {
                        let all_lbl = tr("全部表", "All sheets");
                        let label = match ctx.review.zh_preview_sheet {
                            Some(i) => ctx.wb.sheet(i).name.clone(),
                            None => all_lbl.to_string(),
                        };
                        let sheet_names: Vec<String> =
                            ctx.wb.sheets.iter().map(|s| s.name.clone()).collect();
                        let combo_w = if en { 130.0_f32 } else { 116.0_f32 };
                        let opt_w = if en { 118.0_f32 } else { 104.0_f32 };
                        ui_kit::combo_box_custom(ui, "zh_prev_sheet", &label, combo_w, |ui, close| {
                            if ui_kit::combo_option_row(
                                ui,
                                all_lbl,
                                ctx.review.zh_preview_sheet.is_none(),
                                opt_w,
                            )
                            .clicked()
                            {
                                ctx.review.zh_preview_sheet = None;
                                variant_changed = true;
                                *close = true;
                            }
                            for (i, name) in sheet_names.iter().enumerate() {
                                if ui_kit::combo_option_row(
                                    ui,
                                    name,
                                    ctx.review.zh_preview_sheet == Some(i),
                                    opt_w,
                                )
                                .clicked()
                                {
                                    ctx.review.zh_preview_sheet = Some(i);
                                    variant_changed = true;
                                    *close = true;
                                }
                            }
                        });
                    }
                    ui.separator();
                    ui.label(
                        egui::RichText::new(tr("目标:", "Target:"))
                            .size(ui_kit::T_BODY)
                            .color(pal.text_weak),
                    );
                    variant_changed |= ui
                        .radio_value(
                            &mut ctx.review.zh_preview_variant,
                            sheetcore::zhconv::Variant::Generic,
                            tr("通用繁体", "Generic Traditional"),
                        )
                        .changed();
                    variant_changed |= ui
                        .radio_value(
                            &mut ctx.review.zh_preview_variant,
                            sheetcore::zhconv::Variant::Taiwan,
                            tr("台湾正体", "Taiwan Traditional"),
                        )
                        .changed();
                    variant_changed |= ui
                        .radio_value(
                            &mut ctx.review.zh_preview_variant,
                            sheetcore::zhconv::Variant::HongKong,
                            tr("香港繁体", "Hong Kong Traditional"),
                        )
                        .changed();
                });
            });
            let summary = if en {
                format!(
                    "{} cell(s) {} will be changed (only differences shown)",
                    ctx.review.zh_preview.len(),
                    if ctx.review.zh_preview_all_sheets {
                        "across workbook"
                    } else {
                        "in selection"
                    }
                )
            } else {
                format!(
                    "{}共 {} 个可转换单元格",
                    if ctx.review.zh_preview_all_sheets {
                        "整簿内"
                    } else {
                        "选区内"
                    },
                    ctx.review.zh_preview.len()
                )
            };
            ui.label(
                egui::RichText::new(summary)
                    .size(ui_kit::T_SMALL)
                    .color(pal.text_weak),
            );
            if ctx.review.zh_preview.is_empty() {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(tr(
                            "选区里没有需要转换的内容。",
                            "No text needs conversion.",
                        ))
                        .size(12.0)
                        .color(pal.text_weak),
                    );
                });
            } else {
                let all_sheets = ctx.review.zh_preview_all_sheets;
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("zh_preview_scroll")
                        .max_height(330.0)
                        .auto_shrink([false, true])
                        .show_rows(
                            ui,
                            20.0,
                            ctx.review.zh_preview.len(),
                            |ui, row_range| {
                                ui.visuals_mut().widgets = base_widgets.clone();
                                let col_w = ui_kit::preview_column_width(
                                    ui, 2, 110.0 + 16.0, ui.spacing().item_spacing.x * 1.5, 48.0, 280.0,
                                );
                                for idx in row_range {
                                    let (si, r, c, ref old, ref new) = ctx.review.zh_preview[idx];
                                    ui.horizontal(|ui| {
                                        let addr = if all_sheets {
                                            let name = &ctx.wb.sheet(si).name;
                                            format!("{name}!{}", cell_name(r, c))
                                        } else {
                                            cell_name(r, c)
                                        };
                                        ui.add_sized(
                                            [110.0, 20.0],
                                            egui::Label::new(
                                                egui::RichText::new(addr)
                                                    .size(11.0)
                                                    .monospace()
                                                    .color(pal.text),
                                            )
                                            .truncate(),
                                        );
                                        ui.add_sized(
                                            [col_w, 20.0],
                                            egui::Label::new(
                                                egui::RichText::new(old.as_str())
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            )
                                            .truncate(),
                                        );
                                        ui.label(
                                            egui::RichText::new("→")
                                                .size(11.0)
                                                .color(pal.text_muted),
                                        );
                                        ui.add_sized(
                                            [col_w, 20.0],
                                            egui::Label::new(
                                                egui::RichText::new(new.as_str())
                                                    .size(11.0)
                                                    .color(pal.text),
                                            )
                                            .truncate(),
                                        );
                                    });
                                }
                            },
                        );
                });
            }
            let (ok_clicked, cancel_clicked) = ui_kit::footer_ok_cancel(
                ui,
                tr("应用转换", "Apply Conversion"),
                !ctx.review.zh_preview.is_empty(),
                tr("取消", "Cancel"),
            );
            if ok_clicked {
                apply = true;
            }
            if cancel_clicked {
                ctx.review.zh_preview_dlg = false;
            }
        });
        (open, apply, variant_changed)
    };
    if variant_changed {
        {
            let ctx = host.ctx_mut();
            let v = ui_prefs::variant_to_u8(ctx.review.zh_preview_variant);
            if ctx.prefs.zh_variant != v {
                ctx.prefs.zh_variant = v;
                ctx.prefs.save();
            }
        }
        zh_preview_scan(host);
    }
    if apply {
        zh_apply_preview(host);
    }
    if !open {
        host.ctx_mut().review.zh_preview_dlg = false;
    }
}

/// 中文简繁转换：把选区里的文本单元格整段转换（词组优先，见 core::zhconv）。
pub(crate) fn zh_convert<H: ReviewSecurityHost>(
    host: &mut H,
    to_trad: bool,
    variant: sheetcore::zhconv::Variant,
) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if to_trad {
        let ctx = host.ctx_mut();
        let v = ui_prefs::variant_to_u8(variant);
        if ctx.prefs.zh_variant != v {
            ctx.prefs.zh_variant = v;
            ctx.prefs.save();
        }
    }
    if host.edit_blocked() {
        return;
    }
    let Some(selected) = selected_text_keys(host) else {
        return;
    };
    let (sheet_idx, focus, keys, writes) = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let mut keys: Vec<(u32, u32)> = Vec::new();
        let mut writes: Vec<sheetcore::tx::CellWrite> = Vec::new();
        let sh = ctx.wb.sheet(si);
        for (r, c) in selected {
            let Some(cell) = sh.get(r, c) else { continue };
            if cell.formula.is_some() {
                continue;
            }
            let Value::Text(t) = &cell.value else {
                continue;
            };
            let new = if to_trad {
                sheetcore::zhconv::to_traditional_with(t, variant)
            } else {
                sheetcore::zhconv::to_simplified(t)
            };
            if new.as_str() != t.as_ref() {
                keys.push((r, c));
                writes.push(sheetcore::tx::CellWrite::cell(
                    r,
                    c,
                    Cell {
                        value: Value::Text(new.into()),
                        formula: None,
                    },
                ));
            }
        }
        (si, (si, ctx.sel.0, ctx.sel.1), keys, writes)
    };
    if writes.is_empty() {
        *host.ctx_mut().status = tr(
            "选区里没有需要转换的文本",
            "No text to convert in selection",
        )
        .into();
        return;
    }
    if host.keys_overlap_any_pivot(sheet_idx, &keys) {
        *host.ctx_mut().status = tr(
            "不能对数据透视表区域执行简繁转换",
            "Cannot run Chinese conversion on a PivotTable range",
        )
        .into();
        return;
    }
    let tx_label = if to_trad {
        tr("简转繁", "Simplified to Traditional")
    } else {
        tr("繁转简", "Traditional to Simplified")
    };
    if !host.write_preflight(&keys, tx_label) {
        return;
    }
    let n = writes.len();
    match host.execute_sheet_batches(
        vec![sheetcore::tx::CellBatchIntent::new(sheet_idx, writes)],
        tx_label,
        focus,
    ) {
        Ok(_) => {
            *host.ctx_mut().status = if en {
                let label = if to_trad {
                    match variant {
                        sheetcore::zhconv::Variant::Generic => {
                            "Simplified to Traditional (Generic)"
                        }
                        sheetcore::zhconv::Variant::Taiwan => "Simplified to Traditional (Taiwan)",
                        sheetcore::zhconv::Variant::HongKong => {
                            "Simplified to Traditional (Hong Kong)"
                        }
                    }
                } else {
                    "Traditional to Simplified"
                };
                format!("{label}: converted {n} cell(s)")
            } else {
                let label = if to_trad {
                    match variant {
                        sheetcore::zhconv::Variant::Generic => "简转繁（通用）",
                        sheetcore::zhconv::Variant::Taiwan => "简转繁（台湾正体）",
                        sheetcore::zhconv::Variant::HongKong => "简转繁（香港繁体）",
                    }
                } else {
                    "繁转简"
                };
                format!("{label}：已转换 {n} 个单元格")
            };
        }
        Err(err) => {
            if !err.is_empty() {
                *host.ctx_mut().status = err;
            }
        }
    }
}

// ============================================================================
// 2. 拼写与排版校对检查
// ============================================================================

#[derive(PartialEq)]
pub(crate) struct ProofScope {
    doc_uid: u64,
    sheet: u64,
    coordinates: u64,
    cells: sheetcore::store::CellVersion,
    range: Option<Vec<(u32, u32, u32, u32)>>,
}

fn proof_scope<H: ReviewSecurityHost>(host: &mut H) -> ProofScope {
    let selected = host.ctx_mut().review.proof_only_sel;
    let selection = selected.then(|| review_selection(host));
    let ctx = host.ctx_mut();
    let sh = ctx.wb.sheet(*ctx.sheet_idx);
    ProofScope {
        doc_uid: ctx.doc_uid,
        sheet: sh.identity,
        coordinates: sh.coordinate_revision(),
        cells: sh.cell_version().clone(),
        range: selection,
    }
}

/// 按当前范围重扫：整表或选区。
pub(crate) fn proof_rescan<H: ReviewSecurityHost>(host: &mut H) {
    let scope = proof_scope(host);
    let ctx = host.ctx_mut();
    let mut issues = sheetcore::proof::scan(ctx.wb.sheet(*ctx.sheet_idx), &ctx.review.proof_rules);
    if let Some(rects) = &scope.range {
        let index = crate::fill_ops::ClearRectIndex::new(rects);
        issues.retain(|i| {
            index
                .as_ref()
                .is_some_and(|idx| idx.contains_point(i.row, i.col))
        });
    }
    ctx.review.proof_list = issues;
    ctx.review.proof_scope = Some(scope);
    ctx.review.proof_revision = ctx.review.proof_revision.wrapping_add(1);
}

// A stale click must not confirm the newly scanned results. This also keeps
// a previous list row from redirecting a double click after a peer insert.
fn proof_targets_current<H: ReviewSecurityHost>(host: &mut H) -> bool {
    let scope = proof_scope(host);
    let review = host.ctx_mut().review;
    if !review.proof_dlg || review.proof_scope.as_ref() == Some(&scope) {
        return true;
    }
    proof_rescan(host);
    *host.ctx_mut().status = crate::i18n::pick(
        "工作表或选区已改变，已重新检查，请核对后再次确认",
        "The sheet or selection changed. Review the refreshed issues and try again.",
    ).into();
    false
}

fn proof_kind_detail(kind: sheetcore::proof::ProofKind) -> &'static str {
    if !crate::i18n::is_en() {
        return kind.detail();
    }
    use sheetcore::proof::ProofKind;
    match kind {
        ProofKind::DoubleSpace => "Consecutive spaces",
        ProofKind::EdgeSpace => "Leading or trailing spaces",
        ProofKind::FullWidth => "Fullwidth letters/digits (should be halfwidth)",
        ProofKind::RepeatPunct => "Repeated Chinese punctuation",
        ProofKind::HalfPunct => "Halfwidth punctuation inside Chinese text",
        ProofKind::MixedPunct => "Adjacent mixed Chinese punctuation (advisory only)",
    }
}

pub(crate) fn open_proof<H: ReviewSecurityHost>(host: &mut H) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    proof_rescan(host);
    let ctx = host.ctx_mut();
    ctx.review.proof_dlg = true;
    let total = ctx.review.proof_list.len();
    let advisory = ctx
        .review
        .proof_list
        .iter()
        .filter(|i| !i.kind.is_auto_fixable())
        .count();
    *ctx.status = if total == 0 {
        tr("没有发现排版问题", "No proofing issues found").into()
    } else if advisory == 0 {
        if en {
            format!("Found {total} proofing issue(s)")
        } else {
            format!("发现 {total} 处排版问题")
        }
    } else if en {
        format!("Found {total} proofing issue(s) ({advisory} advisory only)")
    } else {
        format!("发现 {total} 处排版问题（其中 {advisory} 处仅提示）")
    };
}

/// 只修指定的几格（双击列表行时用）。
pub(crate) fn proof_fix_cells<H: ReviewSecurityHost>(host: &mut H, mut cells: Vec<(u32, u32)>) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if host.edit_blocked_non_lock() || cells.is_empty() || !proof_targets_current(host) {
        return;
    }
    cells.sort_unstable();
    cells.dedup();
    let si = *host.ctx_mut().sheet_idx;
    if host.keys_overlap_any_pivot(si, &cells) {
        *host.ctx_mut().status = tr(
            "不能直接修改数据透视表中的单元格",
            "Cannot modify cells inside a PivotTable",
        )
        .into();
        return;
    }
    let label = tr("校对修正", "Proofing fix");
    if !host.write_preflight(&cells, label) {
        return;
    }
    let (focus, writes) = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let mut writes = Vec::new();
        for &(r, c) in &cells {
            let Some(cell) = sh.get(r, c) else { continue };
            if cell.formula.is_some() {
                continue;
            }
            let Value::Text(t) = &cell.value else {
                continue;
            };
            let fixed = sheetcore::proof::fix_text(t, &ctx.review.proof_rules);
            if fixed.as_str() == t.as_ref() {
                continue;
            }
            writes.push(sheetcore::tx::CellWrite::cell(
                r,
                c,
                Cell {
                    value: Value::Text(fixed.into()),
                    formula: None,
                },
            ));
        }
        ((si, cells[0].0, cells[0].1), writes)
    };
    if writes.is_empty() {
        return;
    }
    let n = writes.len();
    match host.execute_sheet_batches(
        vec![sheetcore::tx::CellBatchIntent::new(si, writes)],
        label,
        focus,
    ) {
        Ok(_) => {
            proof_rescan(host);
            *host.ctx_mut().status = if en {
                format!("Proofing fix: {n} cell(s)")
            } else {
                format!("校对修正：{n} 个单元格")
            };
        }
        Err(err) => {
            if !err.is_empty() {
                *host.ctx_mut().status = err;
            }
        }
    }
}

/// 按当前规则修正：only_sel=true 只修当前选中的那一格；整表修正时自动跳过受保护表上的锁定单元格并提示。
pub(crate) fn proof_apply_fix<H: ReviewSecurityHost>(host: &mut H, only_sel: bool) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if host.edit_blocked_non_lock() || !proof_targets_current(host) {
        return;
    }
    let (si, cur_sel, mut targets, had_advisory) = {
        let ctx = host.ctx_mut();
        let (r, c) = *ctx.sel;
        let in_scope = |i: &sheetcore::proof::ProofIssue| !only_sel || (i.row == r && i.col == c);
        let had_advisory = ctx
            .review
            .proof_list
            .iter()
            .any(|i| in_scope(i) && !i.kind.is_auto_fixable());
        let mut targets: Vec<(u32, u32)> = ctx
            .review
            .proof_list
            .iter()
            .filter(|i| in_scope(i) && i.kind.is_auto_fixable())
            .map(|i| (i.row, i.col))
            .collect();
        targets.sort_unstable();
        targets.dedup();
        (*ctx.sheet_idx, *ctx.sel, targets, had_advisory)
    };
    if only_sel && host.keys_overlap_any_pivot(si, &targets) {
        *host.ctx_mut().status = tr(
            "不能直接修改数据透视表中的单元格",
            "Cannot modify cells inside a PivotTable",
        )
        .into();
        return;
    }
    if !only_sel {
        targets.retain(|&(r, c)| !host.cell_in_any_pivot(si, r, c));
    }
    if targets.is_empty() {
        *host.ctx_mut().status = if had_advisory {
            tr(
                "仅提示项不支持自动修正，请手动确认",
                "Advisory-only issues require manual review",
            )
            .into()
        } else {
            tr("没有可修正的单元格", "No fixable cells found").into()
        };
        return;
    }
    let label = tr("校对修正", "Proofing fix");
    let skipped_locked = if only_sel {
        if !host.write_preflight(&targets, label) {
            return;
        }
        0usize
    } else {
        let mut unlocked = Vec::with_capacity(targets.len());
        let mut locked_cnt = 0usize;
        for &(r, c) in &targets {
            if host.is_cell_locked_on(si, r, c) {
                locked_cnt += 1;
            } else {
                unlocked.push((r, c));
            }
        }
        if unlocked.is_empty() {
            let _ = host.write_preflight(&targets, label);
            return;
        }
        if !host.write_preflight(&unlocked, label) {
            return;
        }
        targets = unlocked;
        locked_cnt
    };
    let writes = {
        let ctx = host.ctx_mut();
        let sh = ctx.wb.sheet(si);
        let mut writes = Vec::new();
        for &(r, c) in &targets {
            let Some(cell) = sh.get(r, c) else { continue };
            if cell.formula.is_some() {
                continue;
            }
            let Value::Text(t) = &cell.value else {
                continue;
            };
            let fixed = sheetcore::proof::fix_text(t, &ctx.review.proof_rules);
            if fixed.as_str() == t.as_ref() {
                continue;
            }
            writes.push(sheetcore::tx::CellWrite::cell(
                r,
                c,
                Cell {
                    value: Value::Text(fixed.into()),
                    formula: None,
                },
            ));
        }
        writes
    };
    if writes.is_empty() {
        *host.ctx_mut().status = tr("没有可修正的单元格", "No fixable cells found").into();
        return;
    }
    let n = writes.len();
    match host.execute_sheet_batches(
        vec![sheetcore::tx::CellBatchIntent::new(si, writes)],
        label,
        (si, cur_sel.0, cur_sel.1),
    ) {
        Ok(_) => {
            proof_rescan(host);
            *host.ctx_mut().status = if skipped_locked > 0 {
                if en {
                    format!(
                        "Proofing fix: {n} cell(s) (skipped {skipped_locked} locked cell(s))"
                    )
                } else {
                    format!("校对修正：{n} 个单元格（已跳过 {skipped_locked} 个锁定单元格）")
                }
            } else if en {
                format!("Proofing fix: {n} cell(s)")
            } else {
                format!("校对修正：{n} 个单元格")
            };
        }
        Err(err) => {
            if !err.is_empty() {
                *host.ctx_mut().status = err;
            }
        }
    }
}

pub(crate) fn proof_window<H: ReviewSecurityHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, jump, changed, fix_all, fix_one, do_rescan, fix_cells) = {
        let ctx = host.ctx_mut();
        if !ctx.review.proof_dlg {
            return;
        }
        let mut open = true;
        let mut jump: Option<(u32, u32)> = None;
        let mut changed = false;
        let mut fix_all = false;
        let mut fix_one = false;
        let mut do_rescan = false;
        let mut fix_cells: Vec<(u32, u32)> = Vec::new();
        ui_kit::window(
            egui_ctx,
            tr("排版校对", "Text Proofing"),
            if en { 680.0_f32 } else { 620.0_f32 },
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui_kit::dialog_section_title(ui, tr("校对范围与规则", "Scope & Rules"));
                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(
                            &mut ctx.review.proof_only_sel,
                            tr("只查选区", "Selection only"),
                        )
                        .on_hover_text(tr("不勾就查整张表", "Unchecked scans the entire sheet"))
                        .changed();
                    if ui
                        .checkbox(&mut ctx.prefs.proof_group, tr("按类型分组", "Group by type"))
                        .changed()
                    {
                        ctx.prefs.save();
                        changed = true;
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new(tr("检查项：", "Rules:"))
                            .size(ui_kit::T_SMALL)
                            .color(pal.text_weak),
                    );
                    changed |= ui
                        .checkbox(
                            &mut ctx.review.proof_rules.double_space,
                            tr("多个空格", "Multiple spaces"),
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut ctx.review.proof_rules.edge_space,
                            tr("首尾空格", "Leading/trailing spaces"),
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut ctx.review.proof_rules.full_width,
                            tr("全角字母数字", "Fullwidth alphanumeric"),
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut ctx.review.proof_rules.repeat_punct,
                            tr("重复标点", "Repeated punctuation"),
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut ctx.review.proof_rules.half_punct,
                            tr("中文里的半角标点", "Halfwidth punctuation in CJK"),
                        )
                        .changed();
                });
            });
            let total_issues = ctx.review.proof_list.len();
            let fixable_count = ctx
                .review
                .proof_list
                .iter()
                .filter(|i| i.kind.is_auto_fixable())
                .count();
            let advisory_count = total_issues - fixable_count;
            let active_fixable = ctx
                .review
                .proof_list
                .iter()
                .any(|i| (i.row, i.col) == *ctx.sel && i.kind.is_auto_fixable());
            ui.label(
                egui::RichText::new(if advisory_count == 0 {
                    if en {
                        format!(
                            "{total_issues} issue(s) on current sheet (click a row to jump to cell)"
                        )
                    } else {
                        format!(
                            "当前工作表共 {total_issues} 处问题（单击定位，双击修正）"
                        )
                    }
                } else if en {
                    format!(
                        "{total_issues} issue(s) on current sheet ({fixable_count} auto-fixable, {advisory_count} advisory only)"
                    )
                } else {
                    format!(
                        "当前工作表共 {total_issues} 处问题（可自动修正 {fixable_count} 处，仅提示 {advisory_count} 处；单击定位，双击可修正项）"
                    )
                })
                .size(ui_kit::T_SMALL)
                .color(pal.text_weak),
            );
            if ctx.review.proof_list.is_empty() {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(tr("没有发现排版问题。", "No proofing issues found."))
                            .size(12.0)
                            .color(pal.text_weak),
                    );
                });
            } else {
                #[derive(Clone, Copy)]
                enum ProofRow {
                    Header(sheetcore::proof::ProofKind, usize),
                    Item(usize),
                }
                #[derive(Clone)]
                struct ProofViewCache {
                    key: (u64, bool, u64),
                    rows: std::sync::Arc<Vec<ProofRow>>,
                }
                let group_mode = ctx.prefs.proof_group;
                let cache_id = egui::Id::new("proof_window_rows_view_cache");
                let cache_key = (ctx.doc_uid, group_mode, ctx.review.proof_revision);
                let rows_view: std::sync::Arc<Vec<ProofRow>> = if let Some(hit) = egui_ctx.data(|d| {
                    d.get_temp::<ProofViewCache>(cache_id)
                        .filter(|c| c.key == cache_key)
                        .map(|c| c.rows)
                }) {
                    hit
                } else {
                    let mut built: Vec<ProofRow> = Vec::with_capacity(
                        ctx.review.proof_list.len() + if group_mode { 6 } else { 0 },
                    );
                    if group_mode {
                        // O(N) 桶计数分组（proof_list 已按 (row, col) 排好序，直接分 6 桶即保持同组内 (row, col) 升序，无需 O(N log N) 排序）
                        let kind_idx = |k: sheetcore::proof::ProofKind| -> usize {
                            use sheetcore::proof::ProofKind::*;
                            match k {
                                EdgeSpace => 0,
                                DoubleSpace => 1,
                                FullWidth => 2,
                                RepeatPunct => 3,
                                HalfPunct => 4,
                                MixedPunct => 5,
                            }
                        };
                        let kinds = [
                            sheetcore::proof::ProofKind::EdgeSpace,
                            sheetcore::proof::ProofKind::DoubleSpace,
                            sheetcore::proof::ProofKind::FullWidth,
                            sheetcore::proof::ProofKind::RepeatPunct,
                            sheetcore::proof::ProofKind::HalfPunct,
                            sheetcore::proof::ProofKind::MixedPunct,
                        ];
                        let mut buckets: [Vec<usize>; 6] = Default::default();
                        for (idx, it) in ctx.review.proof_list.iter().enumerate() {
                            buckets[kind_idx(it.kind)].push(idx);
                        }
                        for (ki, mut bucket) in buckets.into_iter().enumerate() {
                            if bucket.is_empty() {
                                continue;
                            }
                            if !bucket.is_sorted_by_key(|&idx| {
                                let i = &ctx.review.proof_list[idx];
                                (i.row, i.col)
                            }) {
                                bucket.sort_by_key(|&idx| {
                                    let i = &ctx.review.proof_list[idx];
                                    (i.row, i.col)
                                });
                            }
                            built.push(ProofRow::Header(kinds[ki], bucket.len()));
                            built.extend(bucket.into_iter().map(ProofRow::Item));
                        }
                    } else {
                        built.extend((0..ctx.review.proof_list.len()).map(ProofRow::Item));
                    }
                    let arc = std::sync::Arc::new(built);
                    egui_ctx.data_mut(|d| {
                        d.insert_temp(
                            cache_id,
                            ProofViewCache {
                                key: cache_key,
                                rows: arc.clone(),
                            },
                        );
                    });
                    arc
                };
                let sc_proof_rect = debug_flags::is_set("SC_PROOF_RECT");
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("proof_list_scroll")
                        .max_height(320.0)
                        .auto_shrink([false, true])
                        .show_rows(ui, 22.0, rows_view.len(), |ui, row_range| {
                            ui.visuals_mut().widgets = base_widgets.clone();
                            for vr in row_range {
                                match rows_view[vr] {
                                    ProofRow::Header(kind, n) => {
                                        let hdr_txt = if en {
                                            format!("{} ({n})", proof_kind_detail(kind))
                                        } else {
                                            format!("{}（{n}）", kind.detail())
                                        };
                                        ui.label(
                                            egui::RichText::new(hdr_txt)
                                                .font(ui_kit::medium_in(egui_ctx, 11.0))
                                                .color(pal.accent),
                                        );
                                    }
                                    ProofRow::Item(idx) => {
                                        let it = &ctx.review.proof_list[idx];
                                        let fixable = it.kind.is_auto_fixable();
                                        let row_tip = if fixable {
                                            tr(
                                                "双击定位并修正此单元格",
                                                "Double-click: jump to and fix this cell",
                                            )
                                        } else {
                                            tr(
                                                "仅提示，请手动确认修改（单击定位）",
                                                "Advisory only; review manually (click to jump)",
                                            )
                                        };
                                        let row_resp = ui.horizontal(|ui| {
                                            if ui
                                                .add_sized(
                                                    [64.0, 20.0],
                                                    egui::Link::new(
                                                        egui::RichText::new(cell_name(
                                                            it.row, it.col,
                                                        ))
                                                        .size(11.0)
                                                        .monospace(),
                                                    ),
                                                )
                                                .on_hover_text(row_tip)
                                                .clicked()
                                            {
                                                jump = Some((it.row, it.col));
                                            }
                                            let snippet = if en
                                                && it.kind == sheetcore::proof::ProofKind::FullWidth
                                            {
                                                it.text
                                                    .strip_prefix("含 ")
                                                    .map(|rest| format!("Contains {rest}"))
                                                    .unwrap_or_else(|| it.text.clone())
                                            } else {
                                                it.text.clone()
                                            };
                                            ui.add_sized(
                                                [150.0, 20.0],
                                                egui::Label::new(
                                                    egui::RichText::new(snippet).size(11.0),
                                                )
                                                .truncate(),
                                            );
                                            ui.label(
                                                egui::RichText::new(proof_kind_detail(it.kind))
                                                    .size(11.0)
                                                    .color(pal.text_weak),
                                            );
                                        });
                                        let resp = row_resp
                                            .response
                                            .interact(egui::Sense::click())
                                            .on_hover_text(row_tip);
                                        if sc_proof_rect {
                                            let r = resp.rect;
                                            eprintln!(
                                                "[rect] {} center=({:.0},{:.0}) ppp={:.2} screen={:?}",
                                                cell_name(it.row, it.col),
                                                r.center().x,
                                                r.center().y,
                                                ui.ctx().pixels_per_point(),
                                                ui.ctx().input(|i| i.pointer.latest_pos())
                                            );
                                            if resp.clicked() || resp.double_clicked() {
                                                eprintln!(
                                                    "[row] {} click={} dbl={}",
                                                    cell_name(it.row, it.col),
                                                    resp.clicked(),
                                                    resp.double_clicked()
                                                );
                                            }
                                        }
                                        if resp.double_clicked() {
                                            jump = Some((it.row, it.col));
                                            if fixable {
                                                fix_cells.push((it.row, it.col));
                                            }
                                        }
                                    }
                                }
                            }
                        });
                });
            }
            ui_kit::footer_split(
                ui,
                |ui| {
                    let act_btn = |ui: &mut egui::Ui, label: &str, enabled: bool| -> egui::Response {
                        ui.add_enabled_ui(enabled, |ui| ui_kit::secondary_button(ui, label))
                            .inner
                    };
                    if act_btn(ui, tr("修正全部", "Fix All"), fixable_count > 0)
                        .on_hover_text(tr(
                            "按当前规则修正全部可自动修正问题（可撤销）",
                            "Fix all auto-fixable issues using active rules (undoable)",
                        ))
                        .clicked()
                    {
                        fix_all = true;
                    }
                    if act_btn(ui, tr("修正此单元格", "Fix Active Cell"), active_fixable)
                        .clicked()
                    {
                        fix_one = true;
                    }
                    if act_btn(ui, tr("重新检查", "Recheck"), true).clicked() {
                        do_rescan = true;
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                        ctx.review.proof_dlg = false;
                    }
                },
            );
        });
        (open, jump, changed, fix_all, fix_one, do_rescan, fix_cells)
    };
    if do_rescan || changed {
        proof_rescan(host);
    } else if !fix_cells.is_empty() {
        if proof_targets_current(host) {
            proof_fix_cells(host, fix_cells);
            if let Some((r, c)) = jump {
                host.focus_error_cell(r, c);
            }
        }
    } else if fix_all {
        proof_apply_fix(host, false);
    } else if fix_one {
        proof_apply_fix(host, true);
    } else if let Some((r, c)) = jump
        && proof_targets_current(host)
    {
        host.focus_error_cell(r, c);
    }
    if !open {
        host.ctx_mut().review.proof_dlg = false;
    }
}

// ============================================================================
// 3. 错误检查、文本型数字转换、网格浮标与错误检查选项
// ============================================================================

/// 手动检查和后台标记共享同一套规则，关闭后台标记仍可手动检查。
pub(crate) fn scan_issues(
    wb: &Workbook,
    sheet_idx: usize,
    ec: &ErrorCheckOptions,
) -> Vec<sheetcore::errors::Issue> {
    sheetcore::errors::scan_wb_with_rules(wb, sheet_idx, ec.rules())
}

/// O(1) 检查单个单元格的错误检查类型（供网格「!」浮标使用，不扫描整表）。
pub(crate) fn issue_at_cell(
    wb: &Workbook,
    sheet_idx: usize,
    ec: &ErrorCheckOptions,
    r: u32,
    c: u32,
) -> Option<sheetcore::errors::IssueKind> {
    sheetcore::errors::issue_at_with_rules(wb, sheet_idx, r, c, ec.rules())
}

fn issue_kind_detail(kind: sheetcore::errors::IssueKind) -> &'static str {
    if !crate::i18n::is_en() {
        return kind.detail();
    }
    use sheetcore::errors::IssueKind;
    match kind {
        IssueKind::Div0 => "Divide by Zero Error: denominator is 0 or blank",
        IssueKind::Value => "Value Error: wrong type of argument or operand",
        IssueKind::Ref => "Invalid Cell Reference Error: referenced cell was deleted",
        IssueKind::Name => "Invalid Name Error: unrecognized function or defined name",
        IssueKind::Num => "Number Error: invalid numeric result",
        IssueKind::Na => "Value Not Available Error: lookup found no match",
        IssueKind::Null => "Null Error: specified ranges do not intersect",
        IssueKind::Spill => "Spill Error: spill range is blocked",
        IssueKind::Calc => "Calculation error: check for empty or nested arrays",
        IssueKind::Field => "Field error: the referenced field is missing or unavailable",
        IssueKind::WhitespaceOnly => "This cell contains only whitespace",
        IssueKind::SurroundingWhitespace => "This text has leading or trailing whitespace",
        IssueKind::InconsistentFormula => {
            "Inconsistent Formula: differs from adjacent formulas in this column"
        }
        IssueKind::NumberAsText => {
            "Number Stored as Text: formatted as text or preceded by an apostrophe"
        }
    }
}

/// 打开错误检查：重扫一遍当前表。
pub(crate) fn open_error_check<H: ReviewSecurityHost>(host: &mut H) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let ctx = host.ctx_mut();
    ctx.formula_dlg.error_list = scan_issues(ctx.wb, *ctx.sheet_idx, ctx.ec);
    ctx.formula_dlg.error_dlg = true;
    *ctx.status = if ctx.formula_dlg.error_list.is_empty() {
        tr("当前工作表未发现错误", "No errors found on this sheet").into()
    } else if en {
        format!("Found {} issue(s)", ctx.formula_dlg.error_list.len())
    } else {
        format!("找到 {} 处问题", ctx.formula_dlg.error_list.len())
    };
}

/// 一键将当前选区中所有「文本型数字」转换为真实数值并清除文本格式 `@` / 撇号标记。
pub(crate) fn convert_selection_text_to_numbers<H: ReviewSecurityHost>(host: &mut H) -> usize {
    let sel_rects = host.sel_rects();
    let rects = host.visible_rects_for_filter(&sel_rects);
    let number_rule = sheetcore::errors::ErrorCheckRules {
        number_as_text: true, ..sheetcore::errors::ErrorCheckRules::NONE
    };
    let targets = {
        let ctx = host.ctx_mut();
        let si = *ctx.sheet_idx;
        let mut targets: Vec<(u32, u32)> = Vec::new();
        let sh = ctx.wb.sheet(si);
        for rect in rects {
            for (cr, _) in sh.iter_rect(rect) {
                if sheetcore::errors::issue_at_with_rules(ctx.wb, si, cr.row, cr.col, number_rule)
                    == Some(sheetcore::errors::IssueKind::NumberAsText)
                {
                    targets.push((cr.row, cr.col));
                }
            }
        }
        targets.sort_unstable();
        targets.dedup();
        targets
    };
    convert_text_cells_to_numbers(host, &targets)
}

pub(crate) fn convert_text_cells_to_numbers<H: ReviewSecurityHost>(
    host: &mut H,
    targets: &[(u32, u32)],
) -> usize {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if host.edit_blocked() || targets.is_empty() {
        return 0;
    }
    if !host.write_preflight(targets, tr("转换为数字", "Convert to Number")) {
        return 0;
    }
    let si = *host.ctx_mut().sheet_idx;
    if host.keys_overlap_any_pivot(si, targets) {
        *host.ctx_mut().status = tr(
            "选区包含透视表结果，无法直接转换为数字",
            "Cannot convert values in PivotTable output.",
        )
        .into();
        return 0;
    }
    let txn = host.txn_begin(targets);
    let (si, converted, style_wire) = {
        let ctx = host.ctx_mut();
        let mut converted: Vec<(usize, u32, u32)> = Vec::new();
        let mut style_wire: Vec<(u32, u32, sheetcore::style::CellStyle)> = Vec::new();
        let si = *ctx.sheet_idx;
        let sys = ctx.wb.date_system;
        for &(r, c) in targets {
            let raw = match ctx.wb.sheet(si).get(r, c) {
                Some(cell) if cell.formula.is_none() => match &cell.value {
                    Value::Text(s) => s.to_string(),
                    Value::Number(n)
                        if ctx
                            .wb
                            .styles
                            .get(ctx.wb.sheet(si).style_of(r, c))
                            .format
                            .trim()
                            == "@" =>
                    {
                        n.to_string()
                    }
                    _ => continue,
                },
                _ => continue,
            };
            let parsed = sheetcore::input_parse::parse_cell_input(raw.trim(), "", sys);
            let (num_val, suggest_fmt) = match parsed.value {
                Value::Number(n) if n.is_finite() => (n, parsed.auto_format),
                _ => {
                    let core = raw.trim();
                    let (core_num, pct) = match core.strip_suffix('%') {
                        Some(p) => (p.trim(), true),
                        None => (core, false),
                    };
                    // 逗号不是三位一组的内容猜不准原意，保留原文字
                    let Some(core_num) = sheetcore::input_parse::strip_digit_groups(core_num) else {
                        continue;
                    };
                    // 超过 15 位的卡号、证件号转成数字会丢掉末几位
                    if sheetcore::input_parse::is_long_digit_code(&core_num) {
                        continue;
                    }
                    let Ok(n) = core_num.parse::<f64>() else {
                        continue;
                    };
                    if !n.is_finite() {
                        continue;
                    }
                    if pct {
                        (n / 100.0, Some("0.00%".to_string()))
                    } else {
                        (n, None)
                    }
                }
            };
            ctx.wb.sheet_mut(si).set(
                r,
                c,
                Cell {
                    value: Value::Number(num_val),
                    formula: None,
                },
            );
            let old_sid = ctx.wb.sheet(si).style_of(r, c);
            let old_quote = ctx.wb.styles.quote_of(old_sid);
            let old_st = ctx.wb.styles.get(old_sid);
            if old_st.format.trim() == "@" || old_quote || suggest_fmt.is_some() {
                let mut st = old_st.clone();
                if st.format.trim() == "@" {
                    st.format.clear();
                }
                if st.format.is_empty() {
                    if let Some(fmt) = suggest_fmt {
                        st.format = fmt;
                    }
                }
                let new_sid = ctx.wb.styles.intern_with_quote(st.clone(), false);
                ctx.wb.sheet_mut(si).set_style(r, c, new_sid);
                style_wire.push((r, c, st));
            }
            if ctx.caches.error_marks.remove(&(r, c)) {
                ctx.caches.error_marks_rev = ctx.caches.error_marks_rev.wrapping_add(1);
            }
            converted.push((si, r, c));
        }
        (si, converted, style_wire)
    };
    if converted.is_empty() {
        return 0;
    }
    let _delegated_scope = crate::collab_session::scoped_delegated_post_commit_sync();
    host.txn_end(tr("转换为数字", "Convert to Number"), txn);
    if !style_wire.is_empty() {
        host.broadcast_style(si, style_wire);
    }
    host.recalc_and_broadcast(&converted);
    let ctx = host.ctx_mut();
    *ctx.last_edit = Some(Instant::now());
    *ctx.error_badge_open = false;
    *ctx.status = if en {
        format!("Converted {} number(s) stored as text", converted.len())
    } else {
        format!("已将 {} 个文本型数字转换为数值", converted.len())
    };
    converted.len()
}

pub(crate) fn error_window<H: ReviewSecurityHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (open, jump, ignore_sel, ignore_all, reset_ignored, convert_nums, trim_spaces, options_clicked) = {
        let ctx = host.ctx_mut();
        if !ctx.formula_dlg.error_dlg {
            return;
        }
        let mut open = true;
        let mut jump: Option<(u32, u32)> = None;
        let mut ignore_sel = false;
        let mut ignore_all = false;
        let mut reset_ignored = false;
        let mut convert_nums = false;
        let mut trim_spaces = false;
        let mut options_clicked = false;
        ui_kit::window(
            egui_ctx,
            tr("错误检查", "Error Checking"),
            if en { 660.0_f32 } else { 600.0_f32 },
        )
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.label(
                egui::RichText::new(if en {
                    format!(
                        "{} issue(s) on current sheet (click a row to jump to cell)",
                        ctx.formula_dlg.error_list.len()
                    )
                } else {
                    format!(
                        "当前工作表共 {} 处问题（单击定位单元格）",
                        ctx.formula_dlg.error_list.len()
                    )
                })
                .size(ui_kit::T_SMALL)
                .color(pal.text_weak),
            );
            if ctx.formula_dlg.error_list.is_empty() {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(tr("没有发现错误。", "No errors found."))
                            .size(12.0)
                            .color(pal.text_weak),
                    );
                });
            } else {
                let base_widgets = ui.visuals().widgets.clone();
                ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui_kit::style_list_scrollbar(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("error_list_scroll")
                        .max_height(320.0)
                        .auto_shrink([false, true])
                        .show_rows(
                            ui,
                            20.0,
                            ctx.formula_dlg.error_list.len(),
                            |ui, row_range| {
                                ui.visuals_mut().widgets = base_widgets.clone();
                                for idx in row_range {
                                    let it = &ctx.formula_dlg.error_list[idx];
                                    ui.horizontal(|ui| {
                                        let addr = cell_name(it.row, it.col);
                                        if ui
                                            .add_sized(
                                                [64.0, 20.0],
                                                egui::Link::new(
                                                    egui::RichText::new(addr)
                                                        .size(11.0)
                                                        .monospace(),
                                                ),
                                            )
                                            .clicked()
                                        {
                                            jump = Some((it.row, it.col));
                                        }
                                        ui.add_sized(
                                            [120.0, 20.0],
                                            egui::Label::new(
                                                egui::RichText::new(if it.text.is_empty() {
                                                    "-"
                                                } else {
                                                    it.text.as_str()
                                                })
                                                .size(11.0),
                                            )
                                            .truncate(),
                                        );
                                        ui.label(
                                            egui::RichText::new(issue_kind_detail(it.kind))
                                                .size(11.0)
                                                .color(pal.text_weak),
                                        );
                                    });
                                }
                            },
                        );
                });
            }
            let has_num_as_text = ctx
                .formula_dlg
                .error_list
                .iter()
                .any(|it| it.kind == sheetcore::errors::IssueKind::NumberAsText);
            ui_kit::dialog_card_frame(pal)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(6.0, 6.0);
                        if issue_at_cell(ctx.wb, *ctx.sheet_idx, ctx.ec, ctx.sel.0, ctx.sel.1)
                            .is_some_and(|kind| kind.is_whitespace())
                            && ui_kit::compact_button(ui, tr("清除所选区域前后空格", "Trim Selected Whitespace"))
                                .clicked()
                        {
                            trim_spaces = true;
                        }
                        if has_num_as_text
                            && ui_kit::compact_button(ui, tr("转换为数字", "Convert to Number"))
                                .clicked()
                        {
                            convert_nums = true;
                        }
                        if ui_kit::compact_button(ui, tr("忽略此单元格", "Ignore Cell")).clicked()
                        {
                            ignore_sel = true;
                        }
                        if ui_kit::compact_button(ui, tr("忽略全部", "Ignore All")).clicked() {
                            ignore_all = true;
                        }
                        if ui_kit::compact_button(ui, tr("重置忽略", "Reset Ignored")).clicked() {
                            reset_ignored = true;
                        }
                        if ui_kit::compact_button(ui, tr("重新检查", "Recheck")).clicked() {
                            ctx.formula_dlg.error_list =
                                scan_issues(ctx.wb, *ctx.sheet_idx, ctx.ec);
                        }
                    });
                });
            ui_kit::footer_split(
                ui,
                |ui| {
                    if ui_kit::secondary_button(ui, tr("选项…", "Options...")).clicked() {
                        options_clicked = true;
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                        ctx.formula_dlg.error_dlg = false;
                    }
                },
            );
        });
        (
            open,
            jump,
            ignore_sel,
            ignore_all,
            reset_ignored,
            convert_nums,
            trim_spaces,
            options_clicked,
        )
    };
    if let Some((r, c)) = jump {
        host.focus_error_cell(r, c);
    }
    if trim_spaces {
        host.trim_error_whitespace();
        let ctx = host.ctx_mut();
        ctx.formula_dlg.error_list = scan_issues(ctx.wb, *ctx.sheet_idx, ctx.ec);
    }
    if convert_nums {
        let targets: Vec<(u32, u32)> = host
            .ctx_mut()
            .formula_dlg
            .error_list
            .iter()
            .filter(|it| it.kind == sheetcore::errors::IssueKind::NumberAsText)
            .map(|it| (it.row, it.col))
            .collect();
        convert_text_cells_to_numbers(host, &targets);
        let ctx = host.ctx_mut();
        ctx.formula_dlg.error_list = scan_issues(ctx.wb, *ctx.sheet_idx, ctx.ec);
    }
    if ignore_sel {
        let target = {
            let ctx = host.ctx_mut();
            let (r, c) = *ctx.sel;
            let si = *ctx.sheet_idx;
            (!ctx.wb.sheet(si).ignored_errors.contains(&(r, c))).then_some((si, r, c))
        };
        if let Some((si, r, c)) = target {
            if host
                .commit_peer_eq_meta(
                    si,
                    tr("忽略错误", "Ignore error"),
                    sheetcore::sync::SheetMetaKind::IgnoredErrors(vec![(r, c, true)]),
                )
                .is_err()
            {
                return;
            }
        }
        let ctx = host.ctx_mut();
        let (r, c) = *ctx.sel;
        if ctx.caches.error_marks.remove(&(r, c)) {
            ctx.caches.error_marks_rev = ctx.caches.error_marks_rev.wrapping_add(1);
        }
        ctx.formula_dlg.error_list = scan_issues(ctx.wb, *ctx.sheet_idx, ctx.ec);
        *ctx.status = if en {
            format!("Ignored error in {}", cell_name(r, c))
        } else {
            format!("已忽略 {} 的错误", cell_name(r, c))
        };
    }
    if ignore_all {
        let (si, n, items) = {
            let ctx = host.ctx_mut();
            let si = *ctx.sheet_idx;
            let sh = ctx.wb.sheet(si);
            let all: Vec<(u32, u32)> = ctx
                .formula_dlg
                .error_list
                .iter()
                .map(|i| (i.row, i.col))
                .collect();
            let mut items = Vec::new();
            for &(r, c) in &all {
                if !sh.ignored_errors.contains(&(r, c)) {
                    items.push((r, c, true));
                }
            }
            (si, all.len(), items)
        };
        if !items.is_empty()
            && host
                .commit_peer_eq_meta(
                    si,
                    tr("忽略全部错误", "Ignore all errors"),
                    sheetcore::sync::SheetMetaKind::IgnoredErrors(items),
                )
                .is_err()
        {
            return;
        }
        let ctx = host.ctx_mut();
        if !ctx.caches.error_marks.is_empty() {
            ctx.caches.error_marks.clear();
            ctx.caches.error_marks_rev = ctx.caches.error_marks_rev.wrapping_add(1);
        }
        ctx.formula_dlg.error_list.clear();
        *ctx.status = if en {
            format!("Ignored {n} error(s)")
        } else {
            format!("已忽略 {n} 处错误")
        };
    }
    if options_clicked {
        host.ctx_mut().formula_dlg.ec_options = true;
    }
    if reset_ignored {
        reset_ignored_errors(host);
    }
    if !open {
        host.ctx_mut().formula_dlg.error_dlg = false;
    }
}

/// 活动单元格带错误检查绿三角时，在旁绘出可点击的黄色「!」浮标与快捷处理菜单。
pub(crate) fn draw_error_badge<H: ReviewSecurityHost>(
    host: &mut H,
    egui_ctx: &egui::Context,
    anchor: egui::Pos2,
) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let (kind, is_open) = {
        let ctx = host.ctx_mut();
        let Some(kind) = issue_at_cell(ctx.wb, *ctx.sheet_idx, ctx.ec, ctx.sel.0, ctx.sel.1) else {
            *ctx.error_badge_open = false;
            return;
        };
        (kind, *ctx.error_badge_open)
    };
    let screen = egui_ctx.screen_rect();
    let btn_pos = egui::pos2(
        (anchor.x - 24.0).clamp(screen.left() + 6.0, (screen.right() - 28.0).max(6.0)),
        anchor.y.clamp(screen.top() + 40.0, (screen.bottom() - 32.0).max(40.0)),
    );
    let mut toggle = false;
    egui::Area::new(egui::Id::new("err_check_badge"))
        .order(egui::Order::Foreground)
        .fixed_pos(btn_pos)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            let (r, resp) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::click());
            let fill = if resp.hovered() || is_open {
                pal.warn_bg.lerp_to_gamma(pal.warn_fg, 0.14)
            } else {
                pal.warn_bg
            };
            ui.painter().rect(
                r,
                4.0,
                fill,
                Stroke::new(1.0_f32, pal.warn_border()),
                egui::StrokeKind::Inside,
            );
            ui.painter().text(
                r.center(),
                Align2::CENTER_CENTER,
                "!",
                ui_kit::medium_in(egui_ctx, 12.0),
                pal.warn_fg,
            );
            if resp.on_hover_text(issue_kind_detail(kind)).clicked() {
                toggle = true;
            }
        });
    if toggle {
        let ctx = host.ctx_mut();
        *ctx.error_badge_open = !*ctx.error_badge_open;
        return;
    }
    if !is_open {
        return;
    }
    let pop_w = if en { 244.0_f32 } else { 216.0_f32 };
    let item_w = if en { 238.0_f32 } else { 210.0_f32 };
    let pop_pos = egui::pos2(
        btn_pos.x.min((screen.right() - (pop_w + 14.0_f32)).max(6.0_f32)),
        (btn_pos.y + 22.0).min((screen.bottom() - 140.0).max(40.0)),
    );
    let mut act: u8 = 0;
    let area = egui::Area::new(egui::Id::new("err_check_badge_pop"))
        .order(egui::Order::Foreground)
        .fixed_pos(pop_pos)
        .show(egui_ctx, |ui| {
            ui_kit::popup_frame(ui.style()).show(ui, |ui| {
                ui.set_width(pop_w);
                ui.label(
                    egui::RichText::new(issue_kind_detail(kind))
                        .size(11.0)
                        .color(theme::palette().text_weak),
                );
                ui.separator();
                if kind.is_whitespace()
                    && ui_kit::popup_item(ui, tr("清除前后空字符串", "Trim Whitespace"), true, item_w)
                        .on_hover_text(tr(
                            "清除所选文本两端的空白，保留编号、前导零与字符格式",
                            "Trim the selected text while preserving leading zeros and character formatting",
                        ))
                        .clicked()
                {
                    act = 4;
                }
                if kind == sheetcore::errors::IssueKind::NumberAsText
                    && ui_kit::popup_item(ui, tr("转换为数字", "Convert to Number"), true, item_w)
                        .clicked()
                {
                    act = 1;
                }
                if ui_kit::popup_item(ui, tr("忽略错误", "Ignore Error"), true, item_w).clicked() {
                    act = 2;
                }
                if ui_kit::popup_item(
                    ui,
                    tr("错误检查选项…", "Error Checking Options..."),
                    true,
                    item_w,
                )
                .clicked()
                {
                    act = 3;
                }
            });
        });
    match act {
        4 => {
            host.trim_error_whitespace();
            *host.ctx_mut().error_badge_open = false;
        }
        1 => {
            convert_selection_text_to_numbers(host);
            *host.ctx_mut().error_badge_open = false;
        }
        2 => {
            let rects = host.sel_rects();
            let (si, items) = {
                let ctx = host.ctx_mut();
                let si = *ctx.sheet_idx;
                let sel = *ctx.sel;
                let sh = ctx.wb.sheet(si);
                let mut items = Vec::new();
                if let Some(index) = crate::fill_ops::ClearRectIndex::new(&rects) {
                    // The active cell may have been identified before the sparse
                    // error-marker cache was populated. Only inspect marked hits.
                    let marks = &ctx.caches.error_marks;
                    for (r, c) in marks
                        .iter()
                        .copied()
                        .chain((!marks.contains(&sel)).then_some(sel))
                    {
                        if index.contains_point(r, c) && !sh.ignored_errors.contains(&(r, c)) {
                            items.push((r, c, true));
                        }
                    }
                    items.sort_unstable();
                }
                (si, items)
            };
            if !items.is_empty() {
                let n = items.len();
                let applied = host
                    .commit_peer_eq_meta(
                        si,
                        tr("忽略错误", "Ignore error"),
                        sheetcore::sync::SheetMetaKind::IgnoredErrors(items.clone()),
                    )
                    .unwrap_or(false);
                if applied {
                    let ctx = host.ctx_mut();
                    for &(r, c, _) in &items {
                        if ctx.caches.error_marks.remove(&(r, c)) {
                            ctx.caches.error_marks_rev =
                                ctx.caches.error_marks_rev.wrapping_add(1);
                        }
                    }
                    *ctx.status = if en {
                        format!("Ignored {n} error(s)")
                    } else {
                        format!("已忽略 {n} 处错误")
                    };
                }
            }
            *host.ctx_mut().error_badge_open = false;
        }
        3 => {
            let ctx = host.ctx_mut();
            ctx.formula_dlg.ec_options = true;
            *ctx.error_badge_open = false;
        }
        _ => {
            if egui_ctx.input(|i| i.key_pressed(Key::Escape))
                || (egui_ctx.input(|i| i.pointer.any_click())
                    && egui_ctx
                        .input(|i| i.pointer.interact_pos())
                        .is_some_and(|p| !area.response.rect.contains(p)))
            {
                *host.ctx_mut().error_badge_open = false;
            }
        }
    }
}

pub(crate) fn reset_ignored_errors<H: ReviewSecurityHost>(host: &mut H) {
    let ctx = host.ctx_mut();
    let si = *ctx.sheet_idx;
    let items: Vec<_> = ctx.wb.sheet(si).ignored_errors.iter()
        .map(|&(r, c)| (r, c, false))
        .collect();
    if !items.is_empty() && host.commit_peer_eq_meta(
        si, crate::i18n::pick("重置忽略错误", "Reset Ignored Errors"),
        sheetcore::sync::SheetMetaKind::IgnoredErrors(items),
    ).is_err() {
        return;
    }
    let ctx = host.ctx_mut();
    ctx.caches.diagnostics.reset_marks();
    if ctx.formula_dlg.error_dlg {
        ctx.formula_dlg.error_list = scan_issues(ctx.wb, si, ctx.ec);
    }
    *ctx.status = crate::i18n::pick("已重置本表忽略的错误", "Ignored errors reset for this sheet").into();
}

/// 从单元格或公式选项卡打开应用级错误检查设置。
pub(crate) fn ec_options_window<H: ReviewSecurityHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let ctx = host.ctx_mut();
    if !ctx.formula_dlg.ec_options {
        return;
    }
    let mut open = true;
    let mut changed = false;
    let mut reset_all = false;
    ui_kit::window(
        egui_ctx,
        tr("错误检查选项", "Error Checking Options"),
        if en { 516.0_f32 } else { 488.0_f32 },
    )
    .open(&mut open)
    .show(egui_ctx, |ui| {
        let pal = theme::palette();
        ui.spacing_mut().item_spacing.y = 8.0;
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui_kit::dialog_section_title(ui, tr("后台错误检查", "Background Error Checking"));
            changed |= ctx.ec.background_controls(ui);
        });
        ui_kit::dialog_card_frame(pal).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            ui_kit::dialog_section_title(ui, tr("检查规则", "Error Checking Rules"));
            changed |= ctx.ec.rule_checkboxes(ui);
        });
        ui_kit::footer_split(
            ui,
            |ui| {
                if ui_kit::secondary_button(
                    ui,
                    tr("重置所有忽略的错误", "Reset Ignored Errors"),
                )
                .clicked()
                {
                    reset_all = true;
                }
            },
            |ui| {
                if ui_kit::primary_button(ui, tr("确定", "OK")).clicked() {
                    ctx.formula_dlg.ec_options = false;
                }
            },
        );
    });
    if reset_all {
        reset_ignored_errors(host);
    }
    let ctx = host.ctx_mut();
    if changed {
        ctx.ec.save();
        ctx.caches.diagnostics.reset_marks();
        if ctx.formula_dlg.error_dlg {
            ctx.formula_dlg.error_list = scan_issues(ctx.wb, *ctx.sheet_idx, ctx.ec);
        }
    }
    if !open {
        ctx.formula_dlg.ec_options = false;
    }
}

// ============================================================================
// 4. 工作表 / 工作簿保护对话框
// ============================================================================

fn editable_range_name(
    ranges: &[sheetcore::protection::ProtectedRange],
    entry: &str,
    en: bool,
) -> Result<String, String> {
    let taken = |name: &str| ranges.iter().any(|r| r.title.trim().eq_ignore_ascii_case(name));
    let proposed = entry.trim();
    let title = if proposed.is_empty() {
        let stem = if en { "Range" } else { "区域" };
        let mut n = ranges.len() + 1;
        while taken(&format!("{stem}{n}")) { n += 1; }
        format!("{stem}{n}")
    } else if taken(proposed) || proposed.starts_with('\u{1e}') {
        return Err(if en { "Please choose a different range name." } else { "请使用其他区域名称" }.into());
    } else {
        proposed.to_owned()
    };
    Ok(title)
}

/// 工作表保护：设置/撤销密码。
pub(crate) fn protect_dialog<H: ReviewSecurityHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let cur_rect = host.sel_rect();
    let Some(mut d) = host.ctx_mut().security.protect_dlg.take() else {
        return;
    };
    let scope_ok = {
        let ctx = host.ctx_mut();
        d.scope == (ctx.doc_uid, ctx.wb.sheet(*ctx.sheet_idx).identity)
    };
    if !scope_ok {
        return;
    }
    let allowed_flags: Vec<bool> = if d.unprotect {
        d.ranges
            .iter()
            .map(|pr| host.range_edit_allowed(d.scope.1, pr))
            .collect()
    } else {
        Vec::new()
    };

    let mut open = true;
    let mut apply = false;
    let mut unlock_req: Option<(String, String)> = None;
    let si_for_unlock = *host.ctx_mut().sheet_idx;
    let title = if d.unprotect {
        tr("撤销工作表保护", "Unprotect Sheet")
    } else {
        tr("保护工作表", "Protect Sheet")
    };
    {
        let ctx = host.ctx_mut();
        ui_kit::window(egui_ctx, title, if en { 480.0_f32 } else { 424.0_f32 })
        .scrollable(false)
        .open(&mut open)
        .show(egui_ctx, |ui| {
            let pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 8.0;
            ui_kit::body_above_footer(ui, |ui| {
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("工作表密码", "Sheet Password"));
                    ui.label(
                        egui::RichText::new(if d.unprotect {
                            tr(
                                "输入保护密码（未设密码可直接确定）",
                                "Enter password to unprotect sheet (leave blank if none)",
                            )
                        } else {
                            tr(
                                "设置密码后，锁定单元格将不能编辑；留空表示只防误改、不设密码",
                                "Locked cells cannot be edited while protected. Leave password blank to protect without a password.",
                            )
                        })
                        .size(ui_kit::T_SMALL)
                        .color(pal.text_weak),
                    );
                    ui_kit::field_with_label_width(ui, tr("密码", "Password"), if en { 122.0 } else { 64.0 }, |ui| {
                        let pw_resp = ui_kit::password_input(
                            ui,
                            "protect_sheet_pw",
                            &mut d.pw,
                            if d.unprotect {
                                tr("输入保护密码", "Enter password")
                            } else {
                                tr("留空表示不设密码", "Leave blank for no password")
                            },
                        );
                        ui_kit::autofocus(ui, &pw_resp);
                    });
                    if !d.unprotect {
                        ui_kit::field_with_label_width(ui, tr("确认密码", "Confirm password"), if en { 122.0 } else { 64.0 }, |ui| {
                            ui_kit::password_input(
                                ui,
                                "protect_sheet_confirm",
                                &mut d.confirm,
                                tr("再次输入密码", "Re-enter password"),
                            );
                        });
                    }
                });
                if !d.unprotect {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui_kit::dialog_section_title(
                            ui,
                            tr(
                                "允许此工作表的所有用户进行：",
                                "Allow all users of this worksheet to:",
                            ),
                        );
                        let base_widgets = ui.visuals().widgets.clone();
                        ui_kit::dialog_list_frame(pal).show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui_kit::style_list_scrollbar(ui);
                            egui::ScrollArea::vertical()
                                .id_salt("protect_perms_scroll")
                                .max_height(180.0)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    ui.visuals_mut().widgets = base_widgets;
                                    use sheetcore::protection::ProtPerms as P;
                                    let row = |ui: &mut egui::Ui, label: &str, v: &mut bool| {
                                        ui.checkbox(v, label);
                                    };
                                    let P {
                                        select_locked,
                                        select_unlocked,
                                        format_cells,
                                        format_columns,
                                        format_rows,
                                        insert_columns,
                                        insert_rows,
                                        delete_columns,
                                        delete_rows,
                                        insert_links,
                                        sort,
                                        auto_filter,
                                        pivot_tables,
                                        edit_objects,
                                        edit_scenarios,
                                    } = &mut d.perms;
                                    row(ui, tr("选定锁定单元格", "Select locked cells"), select_locked);
                                    row(
                                        ui,
                                        tr("选定未锁定的单元格", "Select unlocked cells"),
                                        select_unlocked,
                                    );
                                    row(ui, tr("设置单元格格式", "Format cells"), format_cells);
                                    row(ui, tr("设置列格式", "Format columns"), format_columns);
                                    row(ui, tr("设置行格式", "Format rows"), format_rows);
                                    row(ui, tr("插入列", "Insert columns"), insert_columns);
                                    row(ui, tr("插入行", "Insert rows"), insert_rows);
                                    row(ui, tr("删除列", "Delete columns"), delete_columns);
                                    row(ui, tr("删除行", "Delete rows"), delete_rows);
                                    row(ui, tr("插入超链接", "Insert hyperlinks"), insert_links);
                                    row(ui, tr("排序", "Sort"), sort);
                                    row(ui, tr("使用自动筛选", "Use AutoFilter"), auto_filter);
                                    row(
                                        ui,
                                        tr("使用数据透视表", "Use PivotTable and PivotChart"),
                                        pivot_tables,
                                    );
                                    row(ui, tr("编辑对象", "Edit objects"), edit_objects);
                                    row(ui, tr("编辑方案", "Edit scenarios"), edit_scenarios);
                                });
                        });
                    });
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui_kit::dialog_section_title(
                            ui,
                            tr("允许用户编辑的区域", "Allow Users to Edit Ranges"),
                        );
                        let mut add_pr = false;
                        let mut del_pr: Option<usize> = None;
                        ui.horizontal(|ui| {
                            let btn_w = if en { 132.0_f32 } else { 104.0_f32 };
                            let gap = ui.spacing().item_spacing.x;
                            let name_w = (ui.available_width() - btn_w - gap).max(100.0);
                            let _ = ui_kit::singleline_edit(ui, &mut d.new_range_title, |te| {
                                te.hint_text(tr(
                                    "区域名称（留空自动命名）",
                                    "Range title (auto-named if blank)",
                                ))
                                .desired_width(name_w)
                            });
                            if ui_kit::compact_button(ui, tr("添加当前选区", "Add Selection"))
                                .clicked()
                            {
                                add_pr = true;
                            }
                        });
                        ui_kit::password_input(
                            ui,
                            "protect_range_pw_add",
                            &mut d.range_password,
                            tr("区域密码（可选）", "Range password (optional)"),
                        );
                        for (i, pr) in d.ranges.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(format!("{}: {}", pr.title, pr.sqref_string()));
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if ui_kit::compact_danger_button(ui, tr("删除", "Delete"))
                                            .clicked()
                                        {
                                            del_pr = Some(i);
                                        }
                                    },
                                );
                            });
                        }
                        if add_pr {
                            let title = match editable_range_name(&d.ranges, &d.new_range_title, en) {
                                Ok(value) => value,
                                Err(message) => {
                                    d.err = message;
                                    return;
                                }
                            };
                            d.ranges.push(sheetcore::protection::ProtectedRange::new(
                                title,
                                vec![cur_rect],
                                &d.range_password,
                            ));
                            d.new_range_title.clear();
                            d.range_password.clear();
                        }
                        if let Some(i) = del_pr {
                            d.ranges.remove(i);
                        }
                    });
                } else if !d.ranges.is_empty() {
                    ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.y = 6.0;
                        ui_kit::dialog_section_title(
                            ui,
                            tr("允许用户编辑的区域", "Allow Users to Edit Ranges"),
                        );
                        ui_kit::password_input(
                            ui,
                            "protect_range_pw_unlock",
                            &mut d.range_password,
                            tr("输入区域密码", "Enter range password"),
                        );
                        for (idx, pr) in d.ranges.iter().enumerate() {
                            ui.horizontal(|ui| {
                                ui.label(format!("{} ({})", pr.title, pr.sqref_string()));
                                if allowed_flags.get(idx).copied().unwrap_or(false) {
                                    ui.label(
                                        egui::RichText::new(tr("已允许编辑", "Unlocked"))
                                            .size(ui_kit::T_SMALL)
                                            .color(pal.accent),
                                    );
                                } else if ui_kit::compact_button(ui, tr("解锁此区域", "Unlock Range"))
                                    .clicked()
                                {
                                    let sheet = ctx.wb.sheet(si_for_unlock);
                                    if sheet.protected_ranges != d.ranges {
                                        d.err = tr(
                                            "可编辑区域已变更，请重新打开对话框",
                                            "The editable ranges changed. Reopen the dialog."
                                        ).into();
                                        return;
                                    }
                                    unlock_req = Some((
                                        pr.unlock_key(&d.ranges, &sheet.name),
                                        d.range_password.clone(),
                                    ));
                                }
                            });
                        }
                    });
                }
                ui_kit::dialog_card_frame(pal).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 6.0;
                    ui_kit::dialog_section_title(ui, tr("工作簿结构", "Workbook Structure"));
                    ui.checkbox(
                        &mut d.lock_wb_structure,
                        tr(
                            "保护工作簿结构（禁止增删/改名/移动/隐藏工作表）",
                            "Protect workbook structure (prevent adding, deleting, renaming, moving, or hiding sheets)",
                        ),
                    );
                    if ctx
                        .wb
                        .protection
                        .as_ref()
                        .is_some_and(|p| p.lock_structure || p.lock_windows || p.has_password())
                        || d.lock_wb_structure
                    {
                        ui_kit::field_with_label_width(ui, tr("工作簿密码", "Workbook password"), if en { 122.0 } else { 64.0 }, |ui| {
                            ui_kit::password_input(
                                ui,
                                "protect_wb_pw",
                                &mut d.wb_pw,
                                tr("工作簿密码（可选）", "Workbook password (optional)"),
                            );
                        });
                    }
                });
                if !d.err.is_empty() {
                    ui_kit::state_banner(ui, ui_kit::StateKind::Error, &d.err, "");
                }
            });
            let (ok_clicked, cancel_clicked) =
                ui_kit::footer_ok_cancel(ui, tr("确定", "OK"), true, tr("取消", "Cancel"));
            if ok_clicked {
                apply = true;
            }
            if cancel_clicked {
                open = false;
            }
        });
    }
    if let Some((range_title, range_pw)) = unlock_req {
        match host.request_protected_range_unlock(si_for_unlock, &range_title, &range_pw) {
            Ok(_) => {
                d.err.clear();
                open = false;
            }
            Err(err) => {
                d.err = err;
            }
        }
    }
    let ctx = host.ctx_mut();
    if apply {
        if !d.unprotect && d.pw != d.confirm {
            d.err = tr("两次输入的密码不一致", "Passwords do not match").into();
            ctx.security.protect_dlg = Some(d);
            return;
        }
        let si = *ctx.sheet_idx;
        if d.unprotect
            && !ctx
                .wb
                .sheet(si)
                .protection
                .as_ref()
                .is_some_and(|p| p.verify(&d.pw))
        {
            d.err = tr("工作表密码不正确", "Incorrect sheet password").into();
            ctx.security.protect_dlg = Some(d);
            return;
        }
        let prior_lock = ctx.wb.protection.as_ref().is_some_and(|p| p.lock_structure);
        let wb_kind = if d.lock_wb_structure != prior_lock {
            let before_wb = ctx.wb.protection.clone().map(Box::new);
            let after_wb = if let Some(mut wp) = ctx.wb.protection.clone() {
                if !wp.verify(&d.wb_pw) {
                    d.err = tr(
                        "工作簿结构保护密码不正确",
                        "Incorrect workbook protection password",
                    )
                    .into();
                    ctx.security.protect_dlg = Some(d);
                    return;
                }
                if d.lock_wb_structure
                    && !wp.lock_structure
                    && !wp.lock_windows
                    && !wp.has_password()
                {
                    let mut next = sheetcore::protection::WorkbookProtection::new_with_password(
                        &d.wb_pw, true, false,
                    );
                    next.copy_revision_protection_from(&wp);
                    Some(Box::new(next))
                } else {
                    wp.lock_structure = d.lock_wb_structure;
                    if !wp.lock_structure && !wp.lock_windows {
                        wp.clear_workbook_password();
                    }
                    (wp.lock_structure || wp.lock_windows || wp.has_revision_protection())
                        .then(|| Box::new(wp))
                }
            } else {
                Some(Box::new(
                    sheetcore::protection::WorkbookProtection::new_with_password(
                        &d.wb_pw, true, false,
                    ),
                ))
            };
            Some(sheetcore::sync::SheetMetaKind::WorkbookProtection {
                before: before_wb,
                after: after_wb,
                password: (ctx.wb.protection.is_some() || !d.wb_pw.is_empty())
                    .then(|| d.wb_pw.clone()),
            })
        } else {
            None
        };
        let sh_cur = ctx.wb.sheet(si);
        let before_sh = sh_cur.protection.clone().map(Box::new);
        let before_ranges = sh_cur.protected_ranges.clone();
        let after_ranges = if d.unprotect {
            before_ranges.clone()
        } else {
            d.ranges.clone()
        };
        let after_sh = if d.unprotect {
            None
        } else {
            let mut p = sheetcore::protection::SheetProtection::new_with_password(&d.pw);
            p.perms = d.perms;
            // objects/scenarios 与「编辑对象/编辑方案」是同一件事的两种写法
            p.objects = !d.perms.edit_objects;
            p.scenarios = !d.perms.edit_scenarios;
            Some(Box::new(p))
        };
        let sh_kind = sheetcore::sync::SheetMetaKind::SheetProtection {
            before: before_sh,
            after: after_sh,
            before_ranges,
            after_ranges,
            password: d.unprotect.then(|| d.pw.clone()),
        };
        // 同一设置窗内第二项不合格时，第一项也尚未提交。
        // 提交入口保留实时复核；此处只消除确定可知的预检失败。
        let verdict = ctx.wb.sheet_meta_admission(si, &sh_kind);
        if let Err(err) = verdict {
            d.err = err.to_owned();
            ctx.security.protect_dlg = Some(d);
            return;
        }
        drop(ctx);
        if let Some(wk) = wb_kind
            && let Err(err) = host.commit_peer_eq_meta(
                0,
                tr("保护工作簿结构", "Protect Workbook Structure"),
                wk,
            )
        {
            d.err = err;
            host.ctx_mut().security.protect_dlg = Some(d);
            return;
        }
        let sh_label = if d.unprotect {
            tr("撤销工作表保护", "Unprotect Sheet")
        } else {
            tr("保护工作表", "Protect Sheet")
        };
        if let Err(err) = host.commit_peer_eq_meta(si, sh_label, sh_kind) {
            d.err = err;
            host.ctx_mut().security.protect_dlg = Some(d);
            return;
        }
        let ctx = host.ctx_mut();
        ctx.range_grants
            .retain(|(doc, sheet, _)| (*doc, *sheet) != d.scope);
        *ctx.status = if d.unprotect {
            tr("已撤销工作表保护", "Sheet unprotected").into()
        } else {
            tr("工作表已保护", "Sheet protected").into()
        };
        return;
    }
    if open {
        ctx.security.protect_dlg = Some(d);
    }
}

// ============================================================================
// 5. 辅助功能检查器
// ============================================================================

fn a11y_kind_label(kind: sheetcore::a11y::IssueKind) -> &'static str {
    if !crate::i18n::is_en() {
        return kind.label();
    }
    use sheetcore::a11y::IssueKind;
    match kind {
        IssueKind::MergedCells => "Merged cells",
        IssueKind::EmptyHeader => "Empty header cell",
        IssueKind::PictureAltText => "Missing alt text on picture",
        IssueKind::EmptyTextBox => "Empty text box",
        IssueKind::DefaultSheetName => "Default sheet name",
        IssueKind::SparklineHeader => "Sparkline missing header",
    }
}

fn a11y_kind_advice(kind: sheetcore::a11y::IssueKind) -> &'static str {
    if !crate::i18n::is_en() {
        return kind.advice();
    }
    use sheetcore::a11y::IssueKind;
    match kind {
        IssueKind::MergedCells => {
            "Screen readers skip covered cells in merged ranges; prefer Center Across Selection"
        }
        IssueKind::EmptyHeader => {
            "Blank header cells leave columns unnamed for screen readers; add a column header"
        }
        IssueKind::PictureAltText => {
            "Add alternative text so screen readers can describe the picture"
        }
        IssueKind::EmptyTextBox => {
            "Empty text boxes disrupt reading order; add text or remove it"
        }
        IssueKind::DefaultSheetName => {
            "Use a descriptive sheet name (e.g. Jan Sales) instead of Sheet1"
        }
        IssueKind::SparklineHeader => {
            "Sparklines contain no text; add a column header to describe the series"
        }
    }
}

fn a11y_issue_detail_en(it: &sheetcore::a11y::Issue) -> String {
    use sheetcore::a11y::IssueKind;
    match it.kind {
        IssueKind::MergedCells => {
            if let Some((span, rest)) = it.detail.split_once(" 合并了 ") {
                if let Some((rows, cols_part)) = rest.split_once(" 行 × ") {
                    if let Some(cols) = cols_part.strip_suffix(" 列") {
                        return format!(
                            "{} merges {} rows × {} cols",
                            span.replace('-', ":"),
                            rows,
                            cols
                        );
                    }
                }
            }
            it.detail.clone()
        }
        IssueKind::EmptyHeader => it
            .detail
            .strip_suffix(" 是空的")
            .map(|addr| format!("{addr} is empty"))
            .unwrap_or_else(|| it.detail.clone()),
        IssueKind::PictureAltText => {
            if let Some(rest) = it.detail.strip_prefix("图片部件 ") {
                if let Some((part, loc_part)) = rest.split_once("（位置 ") {
                    if let Some(addr) = loc_part.strip_suffix('）') {
                        return format!("Picture {part} (at {addr})");
                    }
                }
            }
            it.detail.clone()
        }
        IssueKind::EmptyTextBox => it
            .detail
            .strip_suffix(" 没有文字")
            .map(|name| format!("{name} has no text"))
            .unwrap_or_else(|| it.detail.clone()),
        IssueKind::DefaultSheetName => it
            .detail
            .strip_prefix("名字是「")
            .and_then(|s| s.strip_suffix('」'))
            .map(|name| format!("Named \"{name}\""))
            .unwrap_or_else(|| it.detail.clone()),
        IssueKind::SparklineHeader => {
            if let Some((sp, rest)) = it.detail.split_once(" 的迷你图，表头 ") {
                if let Some(hr) = rest.strip_suffix(" 是空的") {
                    return format!("Sparkline at {sp}; header {hr} is empty");
                }
            }
            it.detail.clone()
        }
    }
}

pub(crate) fn a11y_scan<H: ReviewSecurityHost>(host: &mut H) {
    let en = crate::i18n::is_en();
    let ctx = host.ctx_mut();
    ctx.review.a11y_list = sheetcore::a11y::scan(ctx.wb);
    ctx.review.a11y_scan_stamp = Some(a11y_structure_stamp(ctx.wb));
    *ctx.status = if en {
        format!("Accessibility Checker: {} issue(s)", ctx.review.a11y_list.len())
    } else {
        format!("辅助功能检查器：{} 项", ctx.review.a11y_list.len())
    };
}

/// 工作表次序与行列结构的摘要，只在结构变动时改变，编辑单元格内容不影响。
fn a11y_structure_stamp(wb: &Workbook) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for sh in &wb.sheets {
        (sh.identity, sh.coordinate_revision()).hash(&mut h);
    }
    h.finish()
}

pub(crate) fn a11y_window<H: ReviewSecurityHost>(host: &mut H, egui_ctx: &egui::Context) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut jump: Option<(usize, (u32, u32))> = None;
    let mut rescan = false;
    {
        let ctx = host.ctx_mut();
        if !ctx.review.a11y_open {
            return;
        }
        let list = &ctx.review.a11y_list;
        // 窗口不锁表格，结果列出后工作表可能增删行列；记住列出时的结构，变动后提醒重新检查。
        let stale = ctx.review.a11y_scan_stamp != Some(a11y_structure_stamp(ctx.wb));
        let width = if en { 660.0_f32 } else { 600.0_f32 };
        ui_kit::window(egui_ctx, tr("辅助功能检查器", "Accessibility Checker"), width)
        .id_salt("a11y_checker")
        .beside_grid()
        .open(&mut open)
        .resizable(true)
        .min_width(460.0)
        .default_size([width, 400.0])
        .scrollable(false)
        .show(egui_ctx, |ui| {
            let n = list.len();
            let a11y_pal = theme::palette();
            ui.spacing_mut().item_spacing.y = 0.0;
            let (text, color) = if n == 0 && !stale {
                (
                    tr(
                        "一切就绪：没有发现辅助功能问题",
                        "No accessibility issues found",
                    )
                    .to_string(),
                    a11y_pal.accent,
                )
            } else if stale {
                (
                    tr(
                        "工作表的行列有变动，下列位置可能不准，请重新检查",
                        "Rows, columns or sheets changed. Recheck to update the locations",
                    )
                    .to_string(),
                    a11y_pal.warn_fg,
                )
            } else {
                (
                    if en {
                        format!("Found {n} issue(s) to review")
                    } else {
                        format!("发现 {n} 项需要处理")
                    },
                    a11y_pal.err_fg,
                )
            };
            ui_kit::dialog_card_frame(a11y_pal)
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(
                        egui::RichText::new(text)
                            .font(ui_kit::medium_in(egui_ctx, 12.0))
                            .color(color),
                    );
                });
            ui.add_space(8.0);
            let draw_list = |ui: &mut egui::Ui, list_h: f32| {
                let cols = [
                    ui_kit::ListCol::Fixed(tr("工作表", "Sheet"), 92.0),
                    ui_kit::ListCol::Fixed(tr("位置", "Cell"), 52.0),
                    ui_kit::ListCol::Flex(tr("问题", "Issue"), 1.2),
                    ui_kit::ListCol::Flex(tr("建议", "Recommendation"), 1.0),
                ];
                ui_kit::list_table(ui, "a11y_rows", &cols, n, 24.0, list_h, |ui, row, col| {
                    let it = &list[row];
                    let (text, color) = match col {
                        0 => (it.sheet_name.clone(), a11y_pal.text),
                        1 => {
                            match it.at {
                                Some((r, c)) => {
                                    if ui_kit::list_link(ui, cell_name(r, c)).clicked() {
                                        jump = Some((row, (r, c)));
                                    }
                                }
                                None => {
                                    ui.label("—");
                                }
                            }
                            return;
                        }
                        2 if en => (
                            format!("{}: {}", a11y_kind_label(it.kind), a11y_issue_detail_en(it)),
                            a11y_pal.text,
                        ),
                        2 => (format!("{}：{}", it.kind.label(), it.detail), a11y_pal.text),
                        _ => (a11y_kind_advice(it.kind).to_string(), a11y_pal.text_weak),
                    };
                    ui.add(
                        egui::Label::new(egui::RichText::new(text).size(12.0).color(color)).truncate(),
                    );
                });
            };
            ui_kit::list_above(ui, "a11y_window", 24.0, draw_list, |ui| {
            ui_kit::footer_split(
                ui,
                |ui| {
                    if ui_kit::secondary_button(ui, tr("重新检查", "Recheck")).clicked() {
                        rescan = true;
                    }
                },
                |ui| {
                    if ui_kit::secondary_button(ui, tr("关闭", "Close")).clicked() {
                        open = false;
                    }
                },
            );
            });
        });
    }
    if rescan {
        a11y_scan(host);
        return;
    }
    if let Some((row, (r, c))) = jump {
        let (target, cur_sheet) = {
            let ctx = host.ctx_mut();
            let it = &ctx.review.a11y_list[row];
            // 工作表可能已移动或删除，以表名为准，不跳到别的表。
            let same = |i: &usize| ctx.wb.sheets.get(*i).is_some_and(|s| s.name == it.sheet_name);
            let found = Some(it.sheet)
                .filter(same)
                .or_else(|| ctx.wb.sheets.iter().position(|s| s.name == it.sheet_name));
            let Some(target) = found else {
                *ctx.status = tr(
                    "该工作表已不存在，请重新检查",
                    "That sheet no longer exists. Recheck to update the list",
                )
                .into();
                ctx.review.a11y_open = open;
                return;
            };
            (target, *ctx.sheet_idx)
        };
        if host.sel_blocked_on(target, r, c) {
            host.block_selection();
            host.ctx_mut().review.a11y_open = open;
            return;
        }
        if target != cur_sheet && !host.switch_sheet_view(target) {
            host.ctx_mut().review.a11y_open = open;
            return;
        }
        host.focus_error_cell(r, c);
    }
    host.ctx_mut().review.a11y_open = open;
}

// ============================================================================
// 6. 编辑与防篡改记录窗口及单条撤回
// ============================================================================

/// 统一编辑与审计记录窗口：单页展示待保存修改与已签名审计提交，支持动态用户下拉筛选、跳转单元格、撤回、严格防篡改升级与导出。
pub(crate) fn revision_panel<H: ReviewSecurityHost>(host: &mut H, egui_ctx: &egui::Context) {
    let tr = crate::i18n::pick;
    let mut open = {
        let ctx = host.ctx_mut();
        if !ctx.review.rev_open {
            return;
        }
        ctx.review.rev_open
    };
    let mut jump: Option<(String, u32, u32)> = None;
    let mut revert = None;
    ui_kit::window(egui_ctx, tr("编辑审计记录", "Edit Audit Log"), 820.0)
        .open(&mut open)
        .resizable(true)
        .collapsible(false)
        .anchor(Align2::CENTER_CENTER, [0.0, -30.0])
        .default_width(820.0)
        .min_width(560.0)
        .frame(
            egui::Frame::window(&egui_ctx.style()).inner_margin(egui::Margin {
                left: 14,
                right: 14,
                top: 8,
                bottom: 10,
            }),
        )
        .show(egui_ctx, |ui| {
            host.draw_unified_audit_panel(ui, &mut jump, &mut revert);
        });
    if let Some((sheet, r, c)) = jump {
        let target = {
            let ctx = host.ctx_mut();
            ctx.wb
                .sheets
                .iter()
                .position(|s| s.name == sheet)
                .map(|si| (si, *ctx.sheet_idx))
        };
        if let Some((si, cur_si)) = target {
            if host.sel_blocked_on(si, r, c) {
                host.block_selection();
            } else if si == cur_si || host.switch_sheet_view(si) {
                host.focus_error_cell(r, c);
                let ctx = host.ctx_mut();
                *ctx.doc_gen = ctx.doc_gen.wrapping_add(1);
            }
        }
    }
    if let Some((i, key)) = revert {
        revert_bound_revision(host, i, Some(key));
    }
    if !open {
        host.ctx_mut().review.rev_open = false;
    }
}

/// 撤回一条本地修订：先确认保护/权限与目标格状态一致，再按 before 写回。
/// 受保护工作表上回退样式时需具备 `ProtOp::FormatCells`，且必须保留目标单元格当前的 `(locked, hidden)` 保护位。
fn prepare_revision<H: ReviewSecurityHost>(
    host: &mut H,
    idx: usize,
    key: sheetcore::revision::RevisionKey,
) -> Result<(Vec<sheetcore::tx::CellBatchIntent>, (usize, u32, u32)), String> {
    use sheetcore::revision::Address;
    use sheetcore::tx::{CellBatchIntent, CellWrite};
    let tr = crate::i18n::pick;
    let label = tr("撤回编辑审计记录", "Revert audit log entry");
    let lost = || tr("记录不完整或位置已变，不能撤回", "Incomplete or displaced entry").to_string();
    let (entry, mut targets) = {
        let ctx = host.ctx_mut();
        if ctx.doc_uid != key.owner {
            return Err(lost());
        }
        let entry = ctx.rev.get(idx).ok_or_else(lost)?;
        let targets = entry.targets(ctx.wb, key).ok_or_else(lost)?;
        for &Address { sheet, row, col, change } in &targets {
            let sh = &ctx.wb.sheets[sheet];
            let ch = &entry.cells[change];
            let now = sh.authored_input(row, col);
            let written = entry.cells_of(change).1;
            let matches = match now {
                Some(ref input) => written.same_input(input),
                None => written.is_blank(),
            };
            // Reverting writes the whole style back, so any later change to it counts. Only
            // the lock flags stay as they are on a protected sheet.
            let protected = sh.protection.as_ref().is_some_and(|p| p.sheet);
            let same_style = |style: &sheetcore::style::CellStyle| {
                let now = ctx.wb.styles.get(sh.style_of(row, col));
                let mut style = style.clone();
                if protected {
                    (style.locked, style.hidden) = (now.locked, now.hidden);
                }
                *now == style
            };
            if !matches
                || sh.spilled.contains(&sheetcore::model::CellRef::new(row, col))
                || sh.is_declared_dynamic_formula(row, col)
                || sh.rich_vm.contains_key(&sheetcore::model::CellRef::new(row, col))
                || ch
                    .after_style
                    .as_ref()
                    .is_some_and(|style| !same_style(style))
            {
                return Err(
                    tr("目标已有后续改动，整条未撤回", "Later edits prevent reverting this entry").into()
                );
            }
        }
        (entry.clone(), targets)
    };
    let first = *targets.first().ok_or_else(lost)?;
    targets.sort_unstable_by_key(|t| (t.sheet, t.row, t.col));
    for part in targets.chunk_by(|a, b| a.sheet == b.sheet) {
        let si = part[0].sheet;
        let keys = part.iter().map(|t| (t.row, t.col)).collect::<Vec<_>>();
        let styles = part
            .iter()
            .filter(|t| entry.cells[t.change].before_style.is_some())
            .map(|t| (t.row, t.col))
            .collect::<Vec<_>>();
        if host.keys_overlap_any_pivot(si, &keys) {
            return Err(tr("不能修改透视表单元格", "Cannot edit a pivot result").into());
        }
        if !host.write_preflight_on(si, &keys, label)
            || !styles.is_empty()
                && !host.write_preflight_on_op(
                    si,
                    &styles,
                    label,
                    sheetcore::protection::ProtOp::FormatCells,
                )
        {
            return Err(host.ctx_mut().status.clone());
        }
    }
    let ctx = host.ctx_mut();
    // An edit boundary or a dialog must not change the target set.
    if ctx.doc_uid != key.owner
        || ctx.rev.get(idx).and_then(|e| e.targets(ctx.wb, key)).is_none_or(|current| {
            current.len() != targets.len() || targets.iter().any(|pos| current.get(pos.change) != Some(pos))
        })
    {
        return Err(lost());
    }
    let mut result = Vec::new();
    for part in targets.chunk_by(|a, b| a.sheet == b.sheet) {
        let si = part[0].sheet;
        let protected = ctx.wb.sheets[si].protection.as_ref().is_some_and(|p| p.sheet);
        let mut writes = Vec::with_capacity(part.len());
        for t in part {
            let ch = &entry.cells[t.change];
            let input = entry.cells_of(t.change).0;
            let write = if let Some(mut style) = ch.before_style.clone() {
                if protected {
                    let current = ctx.wb.styles.get(ctx.wb.sheets[si].style_of(t.row, t.col));
                    style.locked = current.locked;
                    style.hidden = current.hidden;
                }
                CellWrite::cell_and_style(t.row, t.col, input, ctx.wb.styles.intern(style))
            } else {
                CellWrite::cell(t.row, t.col, input)
            };
            writes.push(write);
        }
        result.push(CellBatchIntent::new(si, writes));
    }
    Ok((result, (first.sheet, first.row, first.col)))
}

pub(crate) fn revert_revision<H: ReviewSecurityHost>(host: &mut H, idx: usize) {
    let key = {
        let ctx = host.ctx_mut();
        ctx.rev.get(idx).and_then(|e| e.local_key(ctx.doc_uid))
    };
    revert_bound_revision(host, idx, key);
}

fn set_rev_msg(review: &mut ReviewDialogsState, ok: bool, msg: String) {
    review.rev_msg = msg.clone();
    review.audit_archive_msg = Some((ok, msg));
}

pub(crate) fn revert_bound_revision<H: ReviewSecurityHost>(
    host: &mut H, idx: usize, key: Option<sheetcore::revision::RevisionKey>,
) {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    if host.edit_blocked_non_lock() {
        let ctx = host.ctx_mut();
        set_rev_msg(ctx.review, false, ctx.status.clone());
        return;
    }
    let label = tr("撤回编辑审计记录", "Revert audit log entry");
    let outcome = key.ok_or_else(|| tr(
        "当前记录缺少完整的操作位置，不能撤回",
        "The original editing targets are not available",
    ).to_owned()).and_then(|key| prepare_revision(host,idx,key));
    let (batches,focus) = match outcome {
        Ok(plan) => plan,
        Err(msg) => {
            let ctx = host.ctx_mut();
            *ctx.status = msg.clone();
            set_rev_msg(ctx.review, false, msg);
            return;
        }
    };
    let (who,action) = {
        let ctx = host.ctx_mut();
        let e = &ctx.rev[idx];
        (e.who.clone(),e.label.clone())
    };
    match host.execute_sheet_batches(batches,label,focus) {
        Ok(true) => {},
        Ok(false) => {
            let ctx = host.ctx_mut();
            *ctx.status = tr("目标没有变化", "No change").into();
            set_rev_msg(ctx.review, false, ctx.status.clone());
            return;
        }
        Err(err) => {
            let ctx = host.ctx_mut();
            if !err.is_empty() { *ctx.status = err; }
            set_rev_msg(ctx.review, false, ctx.status.clone());
            return;
        }
    }
    let current = *host.ctx_mut().sheet_idx;
    if current != focus.0 && !host.sel_blocked_on(focus.0,focus.1,focus.2) {
        host.switch_sheet_view(focus.0);
    }
    let ctx = host.ctx_mut();
    *ctx.status = if en {
        format!("Reverted \"{action}\" by {who}")
    } else {
        format!("已撤回 {who} 的「{action}」")
    };
    set_rev_msg(ctx.review, true, ctx.status.clone());
    host.finish_revision_revert();
    // The commit appended the live record. A disk reload here would invalidate all
    // other active revision targets and the freshly produced inverse record.
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_env::TestEnv;

    struct MockReviewHost {
        wb: Workbook,
        sheet_idx: usize,
        doc_uid: u64,
        doc_gen: u64,
        sel: (u32, u32),
        sel_end: (u32, u32),
        status: String,
        review: ReviewDialogsState,
        formula_dlg: FormulaDialogsState,
        security: SecurityDialogsState,
        ec: ErrorCheckOptions,
        prefs: ui_prefs::UiPrefs,
        caches: RenderCacheState,
        error_badge_open: bool,
        last_edit: Option<Instant>,
        range_grants: Vec<(u64, u64, sheetcore::protection::ProtectedRange)>,
        rev: Vec<sheetcore::revision::Entry>,
        txn_labels: Vec<String>,
        meta_labels: Vec<String>,
    }

    impl MockReviewHost {
        fn new() -> Self {
            Self {
                wb: Workbook::new_blank(),
                sheet_idx: 0,
                doc_uid: 1,
                doc_gen: 0,
                sel: (0, 0),
                sel_end: (2, 0),
                status: String::new(),
                review: ReviewDialogsState {
                    rev_open: false,
                    rev_msg: String::new(),
                    rev_filter_who: String::new(),
                    rev_filter_kw: String::new(),
                    rev_filter: Default::default(),
                    audit_blame_popup: None,
                    audit_archive_msg: None,
                    zh_preview_dlg: false,
                    zh_preview: Vec::new(),
                    zh_preview_all_sheets: false,
                    zh_preview_sheet: None,
                    zh_preview_variant: sheetcore::zhconv::Variant::Generic,
                    proof_dlg: false,
                    proof_list: Vec::new(),
                    proof_scope: None,
                    proof_revision: 0,
                    proof_rules: sheetcore::proof::ProofRules::default(),
                    proof_only_sel: false,
                    a11y_open: false,
                    a11y_list: Vec::new(),
                    a11y_scan_stamp: None,
                },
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
                security: SecurityDialogsState {
                    protect_dlg: None,
                    pw_prompt: None,
                    modify_password_prompt: None,
                    file_sharing_dlg: None,
                    resign_dialog: None,
                    native_edit_dialog: None,
                    enc_dlg: None,
                    file_passwords: Default::default(),
                },
                ec: ErrorCheckOptions::default(),
                prefs: ui_prefs::UiPrefs::default(),
                caches: RenderCacheState {
                    view_axes_cache: Default::default(),
                    cf_stats: sheetcore::cf::CfStats::default(),
                    cf_stats_gen: u64::MAX,
                    paint_merges: Default::default(),
                    normal_page_breaks: Default::default(),
                    cf_inputs: Default::default(),
                    outline_cache: None,
                    page_geometry: None,
                    cf_cache: None,
                    stat_cache: None,
                    diagnostics: Default::default(),
                    error_marks: std::collections::HashSet::new(),
                    error_marks_rev: 0,
                    cycles: Vec::new(),
                    dv_cache: Vec::new(),
                    dv_source: None,
                    dv_filtered: None,
                    name_box_match_cache: std::cell::RefCell::new(None),
                    page_scale_cache: std::cell::RefCell::new(None),
                    invalid_cells: Default::default(),
                    invalid_view: None,
                    invalid_job: None,
                    validation_cells: Vec::new(),
                    validation_doc_gen: 0,
                    validation_scope_fp: 0,
                    validation_gen: 0,
                    invalid_gen: u64::MAX,
                    stats_job: None,
                    stats_worker: None,
                    img_cache: crate::ImgCache::default(),
                    image_links: Default::default(),
                    ui_ctx: None,
                },
                error_badge_open: false,
                last_edit: None,
                range_grants: Vec::new(),
                rev: Vec::new(),
                txn_labels: Vec::new(),
                meta_labels: Vec::new(),
            }
        }
    }

    impl ReviewSecurityHost for MockReviewHost {
        fn ctx_mut(&mut self) -> ReviewSecurityCtx<'_> {
            ReviewSecurityCtx {
                wb: &mut self.wb,
                sheet_idx: &mut self.sheet_idx,
                doc_uid: self.doc_uid,
                doc_gen: &mut self.doc_gen,
                sel: &mut self.sel,
                sel_end: &mut self.sel_end,
                status: &mut self.status,
                review: &mut self.review,
                formula_dlg: &mut self.formula_dlg,
                security: &mut self.security,
                ec: &mut self.ec,
                prefs: &mut self.prefs,
                caches: &mut self.caches,
                error_badge_open: &mut self.error_badge_open,
                last_edit: &mut self.last_edit,
                range_grants: &mut self.range_grants,
                rev: &self.rev,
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
        fn sel_rects(&self) -> Vec<(u32, u32, u32, u32)> {
            vec![self.sel_rect()]
        }
        fn visible_rects_for_filter(
            &self,
            rects: &[(u32, u32, u32, u32)],
        ) -> Vec<(u32, u32, u32, u32)> {
            rects.to_vec()
        }
        fn trim_error_whitespace(&mut self) -> bool { unreachable!() }
        fn focus_error_cell(&mut self, row: u32, col: u32) {
            self.sel = (row, col);
            self.sel_end = self.sel;
        }
        fn edit_blocked(&mut self) -> bool {
            false
        }
        fn edit_blocked_non_lock(&mut self) -> bool {
            false
        }
        fn write_preflight(&mut self, _keys: &[(u32, u32)], _label: &str) -> bool {
            true
        }
        fn write_preflight_on(&mut self, _sheet: usize, _keys: &[(u32, u32)], _label: &str) -> bool {
            true
        }
        fn write_preflight_on_op(
            &mut self,
            _sheet: usize,
            _keys: &[(u32, u32)],
            _label: &str,
            _op: sheetcore::protection::ProtOp,
        ) -> bool {
            true
        }
        fn is_cell_locked_on(&self, sheet: usize, r: u32, c: u32) -> bool {
            let sh = self.wb.sheet(sheet);
            sh.protection.as_ref().is_some_and(|p| p.sheet)
                && self.wb.styles.get(sh.style_of(r, c)).locked
        }
        fn sel_blocked_on(&self, _sheet: usize, _r: u32, _c: u32) -> bool {
            false
        }
        fn block_selection(&mut self) {}
        fn execute_sheet_batches(
            &mut self,
            batches: Vec<sheetcore::tx::CellBatchIntent>,
            label: &str,
            _focus: (usize, u32, u32),
        ) -> Result<bool, String> {
            let mut changed = false;
            for batch in batches {
                let sh = self.wb.sheet_mut(batch.sheet);
                for w in batch.writes {
                    if let Some(cell) = w.cell {
                        sh.set(w.row, w.col, cell);
                        changed = true;
                    }
                    if let Some(sid) = w.style {
                        sh.set_style(w.row, w.col, sid);
                        changed = true;
                    }
                }
            }
            if changed {
                self.wb.dirty = true;
                self.doc_gen = self.doc_gen.wrapping_add(1);
                self.txn_labels.push(label.to_string());
            }
            Ok(changed)
        }
        fn keys_overlap_any_pivot(&self, _sheet: usize, _keys: &[(u32, u32)]) -> bool {
            false
        }
        fn cell_in_any_pivot(&self, _sheet: usize, _r: u32, _c: u32) -> bool {
            false
        }
        fn txn_begin(&self, keys: &[(u32, u32)]) -> Vec<sheetcore::undo::CellDelta> {
            sheetcore::undo::capture(self.wb.sheet(self.sheet_idx), self.sheet_idx, keys)
        }
        fn txn_end(&mut self, label: &str, _before: Vec<sheetcore::undo::CellDelta>) {
            self.wb.dirty = true;
            self.doc_gen = self.doc_gen.wrapping_add(1);
            self.txn_labels.push(label.to_string());
        }
        fn broadcast_style(
            &mut self,
            _sheet: usize,
            _items: Vec<(u32, u32, sheetcore::style::CellStyle)>,
        ) {
        }
        fn recalc_and_broadcast(&mut self, _keys: &[(usize, u32, u32)]) {}
        fn fast_recalc_cells(&mut self, _keys: &[(usize, u32, u32)]) {}
        fn ensure_visible(&mut self) {}
        fn switch_sheet_view(&mut self, idx: usize) -> bool {
            self.sheet_idx = idx;
            true
        }
        fn range_edit_allowed(
            &self,
            _identity: u64,
            pr: &sheetcore::protection::ProtectedRange,
        ) -> bool {
            !pr.has_password()
        }
        fn draw_unified_audit_panel(
            &mut self,
            _ui: &mut egui::Ui,
            _jump: &mut Option<(String, u32, u32)>,
            _revert: &mut Option<(usize, sheetcore::revision::RevisionKey)>,
        ) {
        }
        fn finish_revision_revert(&mut self) {}
        fn commit_peer_eq_meta(
            &mut self,
            sheet: usize,
            label: &str,
            kind: sheetcore::sync::SheetMetaKind,
        ) -> Result<bool, String> {
            self.wb
                .sheet_meta_admission(sheet, &kind)
                .map_err(|e| e.to_owned())?;
            let changed = self.wb.apply_local_sheet_meta(sheet, &kind).is_some();
            if changed {
                self.meta_labels.push(label.to_string());
                self.doc_gen = self.doc_gen.wrapping_add(1);
            }
            Ok(changed)
        }
        fn request_protected_range_unlock(
            &mut self,
            sheet: usize,
            title: &str,
            password: &str,
        ) -> Result<bool, String> {
            let pr = self
                .wb
                .verify_protected_range_unlock(sheet, title, password)
                .map_err(|e| e.to_owned())?;
            let id = self.wb.sheet(sheet).identity;
            self.range_grants.push((1, id, pr));
            Ok(true)
        }
    }

    #[test]
    fn zh_preview_and_apply_converts_simplified_text_without_sheet_app() {
        let _env = TestEnv::new("review_sec_zh_preview");
        let mut host = MockReviewHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("财务报表".into()),
                formula: None,
            },
        );
        host.review.zh_preview_dlg = true;
        zh_preview_scan(&mut host);
        assert_eq!(host.review.zh_preview.len(), 1);
        zh_apply_preview(&mut host);
        assert!(!host.review.zh_preview_dlg);
        assert_eq!(host.txn_labels, vec!["简转繁"]);
        let got = host.wb.sheet(0).get(0, 0).unwrap().value.clone();
        assert_ne!(got, Value::Text("财务报表".into()));
    }

    #[test]
    fn proof_and_text_number_conversion_work_on_mock_host() {
        let _env = TestEnv::new("review_sec_proof_num");
        let mut host = MockReviewHost::new();
        host.wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("  前后空格 ".into()),
                formula: None,
            },
        );
        host.wb.sheet_mut(0).set(
            1,
            0,
            Cell {
                value: Value::Text("1234.5".into()),
                formula: None,
            },
        );

        open_proof(&mut host);
        assert!(!host.review.proof_list.is_empty());
        proof_apply_fix(&mut host, false);
        assert_eq!(
            host.wb.sheet(0).get(0, 0).unwrap().value,
            Value::Text("前后空格".into())
        );

        let converted = convert_selection_text_to_numbers(&mut host);
        assert_eq!(converted, 1);
        assert_eq!(
            host.wb.sheet(0).get(1, 0).unwrap().value,
            Value::Number(1234.5)
        );
    }

    #[test]
    fn headless_render_review_and_a11y_dialogs() {
        let _env = TestEnv::new("review_sec_headless");
        let mut host = MockReviewHost::new();
        host.review.zh_preview_dlg = true;
        host.review.proof_dlg = true;
        host.formula_dlg.error_dlg = true;
        host.formula_dlg.ec_options = true;
        host.review.a11y_open = true;
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            zh_preview_window(&mut host, ctx);
            proof_window(&mut host, ctx);
            error_window(&mut host, ctx);
            ec_options_window(&mut host, ctx);
            a11y_window(&mut host, ctx);
        });
        assert!(host.review.a11y_open);
    }

    fn click_dialog_button(
        host: &mut MockReviewHost,
        ctx: &egui::Context,
        label: &str,
    ) {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5));
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let run = |host: &mut MockReviewHost, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024.0, 768.0),
                )),
                events,
                ..Default::default()
            };
            let out = ctx.run(input, |c| protect_dialog(host, c));
            let mut seen = Vec::new();
            out.shapes.iter().for_each(|s| walk(&s.shape, &mut seen));
            seen
        };
        let _ = run(host, vec![]);
        let seen = run(host, vec![]);
        let pos = seen
            .iter()
            .rfind(|(t, _)| t == label)
            .unwrap_or_else(|| panic!("button `{label}` not found in {seen:?}"))
            .1;
        let _ = run(host, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = run(
                host,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }

    #[test]
    fn c3_protect_dialog_empty_password_and_unprotect_hashed_empty_sheet() {
        let _env = TestEnv::new("review_sec_c3_empty_pw");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let ok_label = crate::i18n::pick("确定", "OK");

        // 1. Protecting a sheet with empty password yields has_password() == false.
        let mut host = MockReviewHost::new();
        let scope = (host.doc_uid, host.wb.sheet(0).identity);
        host.security.protect_dlg = Some(crate::ProtectDlg {
            scope,
            unprotect: false,
            ..Default::default()
        });
        click_dialog_button(&mut host, &ctx, ok_label);
        assert!(host.security.protect_dlg.is_none(), "protect dialog should close on OK");
        let prot = host.wb.sheet(0).protection.as_ref().expect("sheet should be protected");
        assert!(!prot.has_password(), "empty password must create passwordless SheetProtection");

        // 2. Unprotecting an externally created sheet that explicitly hashed "" (legacy CE4B)
        //    must pass `Some("")` through `Workbook::sheet_meta_admission` and succeed.
        host.wb.sheet_mut(0).protection = Some(
            sheetcore::protection::parse_tag(r#"<sheetProtection sheet="1" password="CE4B"/>"#)
                .expect("legacy CE4B should parse"),
        );
        assert!(host.wb.sheet(0).protection.as_ref().unwrap().has_password());
        host.security.protect_dlg = Some(crate::ProtectDlg {
            scope,
            unprotect: true,
            ..Default::default()
        });
        click_dialog_button(&mut host, &ctx, ok_label);
        assert!(host.security.protect_dlg.is_none(), "unprotect dialog must succeed for CE4B");
        assert!(host.wb.sheet(0).protection.is_none(), "sheet must be unprotected");

        // 3. Unprotecting an externally created sheet that explicitly SHA-512 hashed "" also succeeds.
        fn b64_encode(bytes: &[u8]) -> String {
            const T: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
            let mut out = String::new();
            for chunk in bytes.chunks(3) {
                let b0 = chunk[0] as u32;
                let b1 = *chunk.get(1).unwrap_or(&0) as u32;
                let b2 = *chunk.get(2).unwrap_or(&0) as u32;
                let n = (b0 << 16) | (b1 << 8) | b2;
                out.push(T[((n >> 18) & 63) as usize] as char);
                out.push(T[((n >> 12) & 63) as usize] as char);
                out.push(if chunk.len() > 1 {
                    T[((n >> 6) & 63) as usize] as char
                } else {
                    '='
                });
                out.push(if chunk.len() > 2 {
                    T[(n & 63) as usize] as char
                } else {
                    '='
                });
            }
            out
        }
        let salt = b"0123456789abcdef";
        let hash = sheetcore::protection::hash_password("", salt, 100);
        let sha_empty = sheetcore::protection::SheetProtection {
            algorithm: "SHA-512".into(),
            hash: b64_encode(&hash),
            salt: b64_encode(salt),
            spin: 100,
            ..Default::default()
        };
        assert!(sha_empty.has_password() && sha_empty.verify(""));
        host.wb.sheet_mut(0).protection = Some(sha_empty);
        host.security.protect_dlg = Some(crate::ProtectDlg {
            scope,
            unprotect: true,
            ..Default::default()
        });
        click_dialog_button(&mut host, &ctx, ok_label);
        assert!(host.security.protect_dlg.is_none(), "unprotect dialog must succeed for SHA-512 empty");
        assert!(host.wb.sheet(0).protection.is_none(), "sheet must be unprotected");
    }

    #[test]
    fn m8_protect_dialog_preserves_workbook_revision_protection_when_toggling_structure() {
        let _env = TestEnv::new("review_sec_m8_rev_preserve");
        let ctx = egui::Context::default();
        ctx.set_fonts(crate::font_defs());
        let ok_label = crate::i18n::pick("确定", "OK");

        let mut host = MockReviewHost::new();
        let rev_only = sheetcore::protection::parse_workbook_tag(
            r#"<workbookProtection lockRevision="1" revisionsPassword="ABCD"/>"#,
        )
        .expect("revision-only protection");
        host.wb.protection = Some(rev_only.clone());
        let scope = (host.doc_uid, host.wb.sheet(0).identity);

        // Turn ON structure protection with password "wbpw" while preserving revision protection.
        host.security.protect_dlg = Some(crate::ProtectDlg {
            scope,
            unprotect: false,
            lock_wb_structure: true,
            wb_pw: "wbpw".into(),
            ..Default::default()
        });
        click_dialog_button(&mut host, &ctx, ok_label);
        assert!(host.security.protect_dlg.is_none());
        let locked = host.wb.protection.as_ref().expect("workbook protection present");
        assert!(locked.lock_structure && locked.verify("wbpw"));
        assert!(locked.lock_revision && locked.revisions_legacy == Some(0xABCD));

        // Turn OFF structure protection with "wbpw": structure lock clears, revision protection remains!
        host.security.protect_dlg = Some(crate::ProtectDlg {
            scope,
            unprotect: true,
            lock_wb_structure: false,
            wb_pw: "wbpw".into(),
            ..Default::default()
        });
        click_dialog_button(&mut host, &ctx, ok_label);
        assert!(host.security.protect_dlg.is_none());
        assert_eq!(
            host.wb.protection.as_ref(),
            Some(&rev_only),
            "disabling structure lock must preserve existing workbook revision protection"
        );
    }

    #[test]
    fn c7_revert_revision_enforces_protection_format_perm_and_preserves_lock_bits() {
        let _env = TestEnv::new("c7-revert-revision-prot");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let unlocked_hidden_bold = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            locked: false,
            hidden: true,
            ..Default::default()
        });
        let locked_bold = app.wb.styles.intern(sheetcore::style::CellStyle {
            bold: true,
            locked: true,
            hidden: false,
            ..Default::default()
        });
        let before_style_with_flipped_bits = sheetcore::style::CellStyle {
            bold: false,
            locked: true,
            hidden: false,
            ..Default::default()
        };
        let after_style = sheetcore::style::CellStyle {
            bold: true,
            locked: false,
            hidden: false,
            ..Default::default()
        };
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("after".into()), formula: None });
            sh.set_style(0, 0, locked_bold);
            sh.protection = Some(sheetcore::protection::SheetProtection::default());
        }
        let mut entry = sheetcore::revision::Entry::new("tester", 0, "edit", "Sheet1");
        entry.cells.push(sheetcore::revision::Change {
            r: 0,
            c: 0,
            before: sheetcore::revision::Snap::from_cell(&Cell {
                value: Value::Text("before".into()),
                formula: None,
            }),
            after: sheetcore::revision::Snap::from_cell(&Cell {
                value: Value::Text("after".into()),
                formula: None,
            }),
            before_style: Some(before_style_with_flipped_bits),
            after_style: Some(after_style),
        });
        entry.bind_local(app.doc_uid, &app.wb, [(0,0,0)].into_iter(), 1);
        app.doc.audit.rev = vec![entry];
        app.wb.dirty = false;

        // 1) Locked cell on protected sheet -> rejected!
        revert_revision(&mut *app, 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("after".into()));
        assert!(!app.wb.dirty);
        assert!(!app.dialogs.review.rev_msg.is_empty());

        // 2) Unlocked cell, but FormatCells == false while entry reverts style -> rejected!
        app.wb.sheet_mut(0).set_style(0, 0, unlocked_hidden_bold);
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = false;
        revert_revision(&mut *app, 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("after".into()));
        assert!(app.wb.styles.get(app.wb.sheet(0).style_of(0, 0)).bold);
        assert!(!app.wb.dirty);

        // 3) Unlocked cell with FormatCells == true -> reverts value & bold while preserving destination (locked=false, hidden=true)!
        app.wb.sheet_mut(0).protection.as_mut().unwrap().perms.format_cells = true;
        revert_revision(&mut *app, 0);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("before".into()));
        let got_st = app.wb.styles.get(app.wb.sheet(0).style_of(0, 0));
        assert!(!got_st.bold, "visual style must be reverted");
        assert!(!got_st.locked, "destination locked=false bit must be preserved on protected sheet");
        assert!(got_st.hidden, "destination hidden=true bit must be preserved on protected sheet");
    }

    #[test]
    fn c9_zh_preview_and_convert_enforce_cross_sheet_protection_and_atomic_undo() {
        let _env = TestEnv::new("c9-zh-cross-sheet-prot");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.wb.sheets.push(sheetcore::Sheet::new("Sheet2"));
        app.wb.sheet_mut(0).set(0, 0, Cell { value: Value::Text("财务报表".into()), formula: None });
        app.wb.sheet_mut(1).set(0, 0, Cell { value: Value::Text("财务报表".into()), formula: None });
        app.wb.sheet_mut(1).protection = Some(sheetcore::protection::SheetProtection::default());
        app.wb.dirty = false;

        // 1) Cross-sheet preview apply: Sheet2 is protected -> atomic reject, NEITHER sheet mutated!
        app.dialogs.review.zh_preview_all_sheets = true;
        app.dialogs.review.zh_preview_dlg = true;
        zh_preview_scan(&mut *app);
        assert_eq!(app.dialogs.review.zh_preview.len(), 2);
        zh_apply_preview(&mut *app);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("财务报表".into()));
        assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("财务报表".into()));
        assert!(!app.wb.dirty);

        // 2) zh_convert on protected sheet -> rejected!
        app.sheet_idx = 1;
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        zh_convert(&mut *app, true, sheetcore::zhconv::Variant::Generic);
        assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("财务报表".into()));
        assert!(!app.wb.dirty);

        // 3) Unprotect Sheet2 -> cross-sheet apply commits BOTH sheets in ONE atomic undo entry!
        app.wb.sheet_mut(1).protection = None;
        app.sheet_idx = 0;
        zh_apply_preview(&mut *app);
        assert!(!app.dialogs.review.zh_preview_dlg);
        assert_ne!(app.wb.sheet(0).value(0, 0), Value::Text("财务报表".into()));
        assert_ne!(app.wb.sheet(1).value(0, 0), Value::Text("财务报表".into()));
        assert_eq!(app.undo.depth(), (1, 0), "multi-sheet zh_apply_preview must record ONE undo step");
        assert!(app.apply_undo(false));
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("财务报表".into()));
        assert_eq!(app.wb.sheet(1).value(0, 0), Value::Text("财务报表".into()));
    }

    #[test]
    fn c10_proof_fix_and_m3_jump_enforce_protection() {
        let _env = TestEnv::new("c10-proof-and-m3");
        let ctx = egui::Context::default();
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        let unlocked_sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });

        // 0) Unprotected sheet with default-styled (style.locked == true) cells:
        //    whole-sheet proof_apply_fix must fix ALL cells cleanly!
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("  normal  ".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("  second  ".into()), formula: None });
        }
        open_proof(&mut *app);
        assert_eq!(app.dialogs.review.proof_list.len(), 2);
        proof_apply_fix(&mut *app, false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("normal".into()));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("second".into()));

        // Now set up a protected sheet with:
        // - A1: locked (default style)
        // - A2: unlocked via cell style (`locked: false`)
        // - A3: default-styled (`locked: true`), unlocked via passwordless `ProtectedRange`
        {
            let sh = app.wb.sheet_mut(0);
            sh.set(0, 0, Cell { value: Value::Text("  locked  ".into()), formula: None });
            sh.set(1, 0, Cell { value: Value::Text("  unlocked  ".into()), formula: None });
            sh.set(2, 0, Cell { value: Value::Text("  range_ok  ".into()), formula: None });
            sh.set_style(1, 0, unlocked_sid);
            sh.protected_ranges.push(sheetcore::protection::ProtectedRange::new(
                "EditableA3",
                vec![(2, 0, 2, 0)],
                "",
            ));
            let mut prot = sheetcore::protection::SheetProtection::default();
            prot.perms.select_locked = false;
            sh.protection = Some(prot);
        }
        app.sel = (1, 0);
        app.sel_end = (1, 0);
        app.wb.dirty = false;

        // 1) proof_fix_cells on locked A1 is rejected with zero mutation.
        proof_fix_cells(&mut *app, vec![(0, 0)]);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("  locked  ".into()));
        assert!(!app.wb.dirty);

        // 2) Whole-sheet proof_apply_fix skips locked A1 and fixes BOTH unlocked A2 and ProtectedRange A3!
        open_proof(&mut *app);
        assert_eq!(app.dialogs.review.proof_list.len(), 3);
        proof_apply_fix(&mut *app, false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("  locked  ".into()));
        assert_eq!(app.wb.sheet(0).value(1, 0), Value::Text("unlocked".into()));
        assert_eq!(app.wb.sheet(0).value(2, 0), Value::Text("range_ok".into()));
        assert!(
            app.status.contains("锁定") || app.status.contains("locked"),
            "status should note skipped locked cell: {}",
            app.status
        );

        // 3) When only locked A1 remains, proof_apply_fix rejects cleanly.
        app.wb.dirty = false;
        proof_apply_fix(&mut *app, false);
        assert_eq!(app.wb.sheet(0).value(0, 0), Value::Text("  locked  ".into()));
        assert!(!app.wb.dirty);

        // 4) M3: focus_error_cell refuses to jump into locked A1 when select_locked == false.
        ReviewSecurityHost::focus_error_cell(&mut *app, 0, 0);
        assert_eq!(app.sel, (1, 0), "selection must remain on unlocked A2");
    }
}

#[cfg(test)]
#[path = "m5p2c_m_security.rs"]
mod m5p2c_m;
