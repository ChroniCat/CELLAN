//! Multi-Level Cascading Dropdown Wizard UI (二级 / 三级联动下拉可视化配置向导).
//!
//! Standalone UI dialog module; strictly built on `ui_kit` widgets, explicit
//! `ScrollArea::auto_shrink([false, false])`, and `Workbook::display_cell`.

use eframe::egui::{self, Pos2, Sense, Vec2};
use sheetcore::cascade_dv::{
    CascadeApplyOptions, CascadeDataLayout, CascadeFormulaPreview, CascadeHelperPlacement,
    CascadeTree, CascadeValidationIntent, DetailSourceSpec, GroupedSourceSpec,
    allocate_helper_sheet_name, build_tree_from_detail, build_tree_from_grouped,
    detect_source_defaults, format_a1_range, parse_a1_cell, parse_a1_range,
    plan_cascade_validation,
};
use sheetcore::model::{Workbook, cell_name, col_label};

use crate::option_pills;
use crate::theme;
use crate::ui_kit;

/// Where generated cascade lookup tables are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HelperStorageMode {
    NewHiddenSheet,
    NewVisibleSheet,
    ExistingArea,
}

/// Persistent modal state owned by `DataDialogsState` (cleared on doc switch/close).
#[derive(Clone, Debug)]
pub(crate) struct CascadeWizardState {
    pub(crate) doc_uid: u64,
    pub(crate) source_sheet: usize,
    pub(crate) layout: CascadeDataLayout,
    pub(crate) source_range_text: String,
    pub(crate) source_l23_sheet: usize,
    pub(crate) source_l23_range_text: String,
    pub(crate) has_header: bool,
    pub(crate) level_count: u8,
    pub(crate) col_l1_offset: usize,
    pub(crate) col_l2_offset: usize,
    pub(crate) col_l3_offset: usize,
    pub(crate) target_sheet: usize,
    pub(crate) target_l1_text: String,
    pub(crate) target_l2_text: String,
    pub(crate) target_l3_text: String,
    pub(crate) helper_mode: HelperStorageMode,
    pub(crate) helper_sheet_name: String,
    pub(crate) helper_area_sheet: usize,
    pub(crate) helper_area_start: String,
    pub(crate) allow_helper_overwrite: bool,
    pub(crate) cascade_clear: bool,
    pub(crate) pill_style: bool,
    pub(crate) allow_blank: bool,
    pub(crate) show_dropdown: bool,
    pub(crate) preview_tree: Option<CascadeTree>,
    pub(crate) preview_error: Option<String>,
    pub(crate) preview_l1_idx: usize,
    pub(crate) preview_l2_idx: usize,
    pub(crate) preview_formulas: Option<CascadeFormulaPreview>,
    pub(crate) preview_dirty: bool,
    pub(crate) submit_error: Option<String>,
}

/// Event emitted back to the thin host adapter in `validation.rs` / `main.rs`.
pub(crate) enum CascadeWizardAction {
    None,
    Close,
    Apply {
        intent: CascadeValidationIntent,
        preview: CascadeFormulaPreview,
    },
}

/// Initialize wizard state with smart defaults inferred from the active sheet & selection.
pub(crate) fn open_state(
    wb: &Workbook,
    doc_uid: u64,
    sheet_idx: usize,
    sel_rect: (u32, u32, u32, u32),
) -> Box<CascadeWizardState> {
    let detected = detect_source_defaults(wb, sheet_idx, sel_rect);
    let target_l3_text = detected
        .target_l3
        .map(format_a1_range)
        .unwrap_or_else(|| {
            let col = detected.target_l2.1.saturating_add(1);
            format_a1_range((detected.target_l2.0, col, detected.target_l2.2, col))
        });
    let mut state = Box::new(CascadeWizardState {
        doc_uid,
        source_sheet: sheet_idx,
        layout: detected.layout,
        source_range_text: format_a1_range(detected.source_rect),
        source_l23_sheet: sheet_idx,
        source_l23_range_text: String::new(),
        has_header: detected.has_header,
        level_count: detected.levels,
        col_l1_offset: 0,
        col_l2_offset: 1,
        col_l3_offset: 2,
        target_sheet: sheet_idx,
        target_l1_text: format_a1_range(detected.target_l1),
        target_l2_text: format_a1_range(detected.target_l2),
        target_l3_text,
        helper_mode: HelperStorageMode::NewHiddenSheet,
        helper_sheet_name: detected.helper_sheet_name,
        helper_area_sheet: sheet_idx,
        helper_area_start: cell_name(detected.helper_area_start.0, detected.helper_area_start.1),
        allow_helper_overwrite: false,
        cascade_clear: true,
        pill_style: false,
        allow_blank: true,
        show_dropdown: true,
        preview_tree: None,
        preview_error: None,
        preview_l1_idx: 0,
        preview_l2_idx: 0,
        preview_formulas: None,
        preview_dirty: true,
        submit_error: None,
    });
    refresh_preview(&mut state, wb);
    state
}

fn build_apply_options(state: &CascadeWizardState) -> Result<CascadeApplyOptions, String> {
    let range_l1 = parse_a1_range(&state.target_l1_text)
        .ok_or_else(|| "一级目标区域格式无效（示例：E2:E100）".to_string())?;
    let range_l2 = parse_a1_range(&state.target_l2_text)
        .ok_or_else(|| "二级目标区域格式无效（示例：F2:F100）".to_string())?;
    let range_l3 = if state.level_count >= 3 {
        Some(
            parse_a1_range(&state.target_l3_text)
                .ok_or_else(|| "三级目标区域格式无效（示例：G2:G100）".to_string())?,
        )
    } else {
        None
    };

    let helper = match state.helper_mode {
        HelperStorageMode::NewHiddenSheet => CascadeHelperPlacement::NewHiddenSheet {
            name: state.helper_sheet_name.clone(),
        },
        HelperStorageMode::NewVisibleSheet => CascadeHelperPlacement::NewVisibleSheet {
            name: state.helper_sheet_name.clone(),
        },
        HelperStorageMode::ExistingArea => {
            let (sr, sc) = parse_a1_cell(&state.helper_area_start)
                .ok_or_else(|| "辅助区域起始单元格无效（示例：AA1）".to_string())?;
            CascadeHelperPlacement::ExistingArea {
                sheet: state.helper_area_sheet,
                start_row: sr,
                start_col: sc,
                allow_overwrite: state.allow_helper_overwrite,
            }
        }
    };

    Ok(CascadeApplyOptions {
        target_sheet: state.target_sheet,
        range_l1,
        range_l2,
        range_l3,
        helper,
        cascade_clear: state.cascade_clear,
        pill_style: state.pill_style,
        allow_blank: state.allow_blank,
        show_dropdown: state.show_dropdown,
    })
}

/// Re-parse source hierarchy and live formula preview from current wizard fields.
pub(crate) fn refresh_preview(state: &mut CascadeWizardState, wb: &Workbook) {
    state.preview_dirty = false;
    state.preview_error = None;
    state.preview_formulas = None;
    state.submit_error = None;

    if state.source_sheet >= wb.sheets.len() {
        state.source_sheet = 0;
    }
    if state.source_l23_sheet >= wb.sheets.len() {
        state.source_l23_sheet = 0;
    }
    if state.target_sheet >= wb.sheets.len() {
        state.target_sheet = 0;
    }
    if state.helper_area_sheet >= wb.sheets.len() {
        state.helper_area_sheet = 0;
    }

    let Some(src_rect) = parse_a1_range(&state.source_range_text) else {
        state.preview_tree = None;
        state.preview_error = Some("数据源区域格式无效（示例：A1:C50）".into());
        return;
    };

    let tree_res = match state.layout {
        CascadeDataLayout::DetailColumns => {
            let col_span = (src_rect.3 - src_rect.1) as usize + 1;
            if col_span < 2 {
                Err("明细层级数据源至少需要 2 列（一级列 + 二级列）".into())
            } else {
                let c1_off = state.col_l1_offset.min(col_span - 1);
                let c2_off = state.col_l2_offset.min(col_span - 1);
                let col_l3 = if state.level_count >= 3 {
                    if col_span < 3 {
                        return {
                            state.preview_tree = None;
                            state.preview_error =
                                Some("三级联动明细数据源至少需要 3 列，或请切换为二级联动".into());
                        };
                    }
                    Some(src_rect.1 + state.col_l3_offset.min(col_span - 1) as u32)
                } else {
                    None
                };
                build_tree_from_detail(
                    wb,
                    &DetailSourceSpec {
                        sheet: state.source_sheet,
                        rect: src_rect,
                        has_header: state.has_header,
                        col_l1: src_rect.1 + c1_off as u32,
                        col_l2: src_rect.1 + c2_off as u32,
                        col_l3,
                    },
                )
            }
        }
        CascadeDataLayout::GroupedColumns => {
            let rect_l23 = if state.level_count >= 3 {
                match parse_a1_range(&state.source_l23_range_text) {
                    Some(r) => Some((state.source_l23_sheet, r)),
                    None => {
                        state.preview_tree = None;
                        state.preview_error = Some(
                            "分组列三级联动需填写「三级分组区域」（表头为二级项，下方为三级项）"
                                .into(),
                        );
                        return;
                    }
                }
            } else {
                None
            };
            build_tree_from_grouped(
                wb,
                &GroupedSourceSpec {
                    sheet: state.source_sheet,
                    rect_l12: src_rect,
                    rect_l23,
                },
            )
        }
    };

    match tree_res {
        Ok(tree) => {
            if state.preview_l1_idx >= tree.nodes.len() {
                state.preview_l1_idx = 0;
                state.preview_l2_idx = 0;
            }
            let l2_len = tree.level2_for(state.preview_l1_idx).len();
            if state.preview_l2_idx >= l2_len {
                state.preview_l2_idx = 0;
            }
            match build_apply_options(state).and_then(|opts| plan_cascade_validation(wb, &tree, &opts))
            {
                Ok((_, preview)) => {
                    state.preview_formulas = Some(preview);
                }
                Err(err) => {
                    state.preview_error = Some(err);
                }
            }
            state.preview_tree = Some(tree);
        }
        Err(err) => {
            state.preview_tree = None;
            state.preview_error = Some(err);
        }
    }
}

fn sheet_picker(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    selected: &mut usize,
    wb: &Workbook,
    width: f32,
) -> bool {
    let mut changed = false;
    let cur_name = wb
        .sheets
        .get(*selected)
        .map(|s| s.name.as_str())
        .unwrap_or("");
    ui_kit::combo_box_custom(ui, id_salt, cur_name, width, |ui, close| {
        for (i, sh) in wb.sheets.iter().enumerate() {
            if ui_kit::combo_option_row(ui, &sh.name, *selected == i, width).clicked() {
                if *selected != i {
                    *selected = i;
                    changed = true;
                }
                *close = true;
            }
        }
    });
    changed
}

fn parse_col_label_0based(raw: &str) -> Option<u32> {
    let trimmed = raw.trim().trim_start_matches('$');
    if trimmed.is_empty() || trimmed.len() > 3 || !trimmed.bytes().all(|b| b.is_ascii_alphabetic())
    {
        return None;
    }
    let mut acc: u32 = 0;
    for b in trimmed.bytes() {
        let d = u32::from(b.to_ascii_uppercase() - b'A') + 1;
        acc = acc.checked_mul(26)?.checked_add(d)?;
    }
    let col = acc.checked_sub(1)?;
    (col < sheetcore::sync::MAX_COLS).then_some(col)
}

fn col_offset_picker(
    ui: &mut egui::Ui,
    id_salt: impl std::hash::Hash,
    offset: &mut usize,
    wb: &Workbook,
    sheet: usize,
    src_rect: (u32, u32, u32, u32),
    has_header: bool,
    width: f32,
) -> bool {
    let mut changed = false;
    let span = (src_rect.3 - src_rect.1) as usize + 1;
    let clamped = (*offset).min(span.saturating_sub(1));
    let label_for = |off: usize| -> String {
        let abs_col = src_rect.1 + off as u32;
        let col_name = col_label(abs_col);
        if has_header {
            let hdr = wb.display_cell(sheet, src_rect.0, abs_col);
            let t = hdr.trim();
            if !t.is_empty() {
                return format!("{col_name} ({t})");
            }
        }
        format!("第 {} 列 ({col_name})", off + 1)
    };
    let cur_label = label_for(clamped);
    let popup_id = ui.make_persistent_id(&id_salt);
    let search_buf_id = popup_id.with("col_search_buf");
    let search_edit_id = popup_id.with("col_search_edit");
    let list_scroll_id = popup_id.with("col_rows");
    let tr = crate::i18n::pick;
    let pal = theme::palette();

    if !ui.memory(|m| m.is_popup_open(popup_id)) {
        ui.ctx()
            .data_mut(|d| d.remove_temp::<String>(search_buf_id));
    }

    ui_kit::combo_box_custom_popup(
        ui,
        id_salt,
        &cur_label,
        width,
        width.max(210.0),
        |ui, max_pop_h, close| {
            let mut query = ui
                .ctx()
                .data(|d| d.get_temp::<String>(search_buf_id))
                .unwrap_or_default();
            let search_resp = ui_kit::compact_text_input(
                ui,
                Some(search_edit_id),
                &mut query,
                tr("筛选列标(如 BM)或标题…", "Filter col (e.g. BM) or header…"),
            );
            let enter_submit = ui_kit::text_edit_enter_submitted(ui, &search_resp);
            ui.add_space(4.0);

            let row_w = ui.available_width().max(width);
            let list_h = (max_pop_h - 34.0).max(96.0);
            let trimmed = query.trim();

            if trimmed.is_empty() {
                egui::ScrollArea::vertical()
                    .id_salt(list_scroll_id)
                    .max_height(list_h)
                    .auto_shrink([false, false])
                    .show_rows(ui, 26.0, span, |ui, row_range| {
                        for off in row_range {
                            let lbl = label_for(off);
                            if ui_kit::combo_option_row(ui, &lbl, *offset == off, row_w).clicked()
                            {
                                if *offset != off {
                                    *offset = off;
                                    changed = true;
                                }
                                *close = true;
                            }
                        }
                    });
            } else {
                let q_upper = trimmed.to_ascii_uppercase();
                let q_lower = trimmed.to_lowercase();
                let exact_off = parse_col_label_0based(trimmed)
                    .filter(|&c| c >= src_rect.1 && c <= src_rect.3)
                    .map(|c| (c - src_rect.1) as usize);
                let sh_opt = wb.sheets.get(sheet);

                let mut matches: Vec<usize> = Vec::new();
                if let Some(eo) = exact_off {
                    matches.push(eo);
                }
                for off in 0..span {
                    if Some(off) == exact_off {
                        continue;
                    }
                    let abs_col = src_rect.1 + off as u32;
                    let col_name = col_label(abs_col);
                    let col_hit = col_name.contains(&q_upper);
                    let hdr_hit = !col_hit
                        && has_header
                        && sh_opt.is_some_and(|sh| sh.get(src_rect.0, abs_col).is_some())
                        && wb
                            .display_cell(sheet, src_rect.0, abs_col)
                            .to_lowercase()
                            .contains(&q_lower);
                    if col_hit || hdr_hit {
                        matches.push(off);
                    }
                }

                if enter_submit && let Some(&first_off) = matches.first() {
                    if *offset != first_off {
                        *offset = first_off;
                        changed = true;
                    }
                    *close = true;
                }

                if matches.is_empty() {
                    ui.label(
                        egui::RichText::new(tr("无匹配列", "No matching columns"))
                            .size(11.0)
                            .color(pal.text_weak),
                    );
                } else {
                    egui::ScrollArea::vertical()
                        .id_salt(list_scroll_id)
                        .max_height(list_h)
                        .auto_shrink([false, false])
                        .show_rows(ui, 26.0, matches.len(), |ui, row_range| {
                            for idx in row_range {
                                let off = matches[idx];
                                let lbl = label_for(off);
                                if ui_kit::combo_option_row(ui, &lbl, *offset == off, row_w)
                                    .clicked()
                                {
                                    if *offset != off {
                                        *offset = off;
                                        changed = true;
                                    }
                                    *close = true;
                                }
                            }
                        });
                }
            }

            if *close {
                ui.ctx()
                    .data_mut(|d| d.remove_temp::<String>(search_buf_id));
            } else {
                ui.ctx().data_mut(|d| d.insert_temp(search_buf_id, query));
            }
        },
    );
    changed
}

/// Draw the Multi-Level Cascading Dropdown Wizard modal window.
pub(crate) fn show_wizard_window(
    ctx: &egui::Context,
    state: &mut CascadeWizardState,
    wb: &Workbook,
    in_collab_room: bool,
) -> CascadeWizardAction {
    if state.preview_dirty {
        refresh_preview(state, wb);
    }

    let tr = crate::i18n::pick;
    let pal = theme::palette();
    let mut open = true;
    let mut apply_clicked = false;
    let mut cancel_clicked = false;
    let mut dirty = false;

    ui_kit::window(
        ctx,
        tr("多级联动下拉列表向导", "Cascading Dropdown Wizard"),
        if crate::i18n::is_en() { 804.0 } else { 760.0 },
    )
    .id_salt("cascade_dv_wizard")
    .collapsible(false)
    .resizable(false)
    .open(&mut open)
    .show(ctx, |ui| {
        ui.spacing_mut().item_spacing.y = 8.0;

        if in_collab_room {
            ui_kit::state_banner(
                ui,
                ui_kit::StateKind::Warn,
                tr("实时协作房间提示", "Live Collaboration Notice"),
                tr(
                    "多级联动向导需原子创建辅助数据、定义名称与数据验证规则，请退出实时协作完成配置后再共享房间。",
                    "Applying a cascading dropdown atomically creates helper data, defined names, and validations. Leave the live room first, configure, then share.",
                ),
            );
        }

        // ---- Card 1: Source Data Layout & Range ----
        ui_kit::dialog_card_frame(pal)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(tr("1. 数据源结构与范围", "1. Source Layout & Range"))
                            .size(13.0)
                            .strong()
                            .color(pal.text),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(lvl) = ui_kit::dialog_segmented_pills(
                            ui,
                            Some(state.level_count),
                            &[
                                (2u8, tr("二级联动", "2-Level")),
                                (3u8, tr("三级联动", "3-Level")),
                            ],
                        ) {
                            state.level_count = lvl;
                            dirty = true;
                        }
                    });
                });

                if let Some(next_layout) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(state.layout),
                    &[
                        (
                            CascadeDataLayout::DetailColumns,
                            tr("明细层级列（如 省/市/区）", "Detail Columns (e.g. Region/City/District)"),
                        ),
                        (
                            CascadeDataLayout::GroupedColumns,
                            tr("分组列（首行为父项，下方为子项）", "Grouped Columns (Header = Parent)"),
                        ),
                    ],
                ) {
                    state.layout = next_layout;
                    dirty = true;
                }

                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(tr("来源表", "Sheet")).size(12.0));
                    if sheet_picker(ui, "cdv_src_sheet", &mut state.source_sheet, wb, 130.0) {
                        dirty = true;
                    }
                    ui.add_space(6.0);
                    ui.label(egui::RichText::new(tr("区域", "Range")).size(12.0));
                    if ui_kit::pick_sheet_input(
                        ui, &mut state.source_range_text, 180.0, "A1:C50",
                        ui_kit::PickField::CascadeSource, Some(&mut state.source_sheet),
                    ).changed()
                    {
                        dirty = true;
                    }
                    if state.layout == CascadeDataLayout::DetailColumns {
                        ui.add_space(6.0);
                        if ui
                            .checkbox(&mut state.has_header, tr("首行为标题行", "First row is header"))
                            .changed()
                        {
                            dirty = true;
                        }
                    }
                });

                if state.layout == CascadeDataLayout::DetailColumns {
                    if let Some(src_rect) = parse_a1_range(&state.source_range_text)
                        && src_rect.3 > src_rect.1
                    {
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new(tr("一级列", "L1 Col")).size(12.0));
                            if col_offset_picker(
                                ui,
                                "cdv_col_l1",
                                &mut state.col_l1_offset,
                                wb,
                                state.source_sheet,
                                src_rect,
                                state.has_header,
                                126.0,
                            ) {
                                dirty = true;
                            }
                            ui.label(egui::RichText::new(tr("二级列", "L2 Col")).size(12.0));
                            if col_offset_picker(
                                ui,
                                "cdv_col_l2",
                                &mut state.col_l2_offset,
                                wb,
                                state.source_sheet,
                                src_rect,
                                state.has_header,
                                126.0,
                            ) {
                                dirty = true;
                            }
                            if state.level_count >= 3 {
                                ui.label(egui::RichText::new(tr("三级列", "L3 Col")).size(12.0));
                                if col_offset_picker(
                                    ui,
                                    "cdv_col_l3",
                                    &mut state.col_l3_offset,
                                    wb,
                                    state.source_sheet,
                                    src_rect,
                                    state.has_header,
                                    126.0,
                                ) {
                                    dirty = true;
                                }
                            }
                        });
                    }
                } else if state.level_count >= 3 {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            egui::RichText::new(tr("三级分组表", "L3 Group Sheet")).size(12.0),
                        );
                        if sheet_picker(
                            ui,
                            "cdv_src_l23_sheet",
                            &mut state.source_l23_sheet,
                            wb,
                            130.0,
                        ) {
                            dirty = true;
                        }
                        ui.add_space(6.0);
                        ui.label(
                            egui::RichText::new(tr("三级分组区域", "L3 Group Range")).size(12.0),
                        );
                        if ui_kit::pick_sheet_input(
                            ui, &mut state.source_l23_range_text, 192.0, "E1:J20",
                            ui_kit::PickField::CascadeGroup, Some(&mut state.source_l23_sheet),
                        ).changed()
                        {
                            dirty = true;
                        }
                    });
                }
            });

        // ---- Card 2: Interactive Hierarchy Preview ----
        ui_kit::dialog_card_frame(pal)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                if let Some(ref tree) = state.preview_tree {
                    let summary = if tree.levels >= 3 {
                        format!(
                            "2. 交互层级预览 — {} 个一级项 · {} 个二级项 · {} 个三级项（点选可联动预览下级）",
                            tree.level1_count(),
                            tree.level2_count(),
                            tree.level3_count()
                        )
                    } else {
                        format!(
                            "2. 交互层级预览 — {} 个一级项 · {} 个二级项（点选可联动预览下级）",
                            tree.level1_count(),
                            tree.level2_count()
                        )
                    };
                    ui.label(egui::RichText::new(summary).size(12.0).strong().color(pal.text));

                    let cols = if tree.levels >= 3 { 3 } else { 2 };
                    let col_w = ((ui.available_width() - 16.0) / cols as f32).max(140.0);
                    let preview_h = 112.0_f32;
                    ui.horizontal(|ui| {
                        // Column 1: Level 1 items
                        ui.vertical(|ui| {
                            ui.set_width(col_w);
                            ui.label(
                                egui::RichText::new(tr("一级选项", "Level 1"))
                                    .size(11.0)
                                    .color(pal.text_weak),
                            );
                            egui::ScrollArea::vertical()
                                .id_salt("cdv_prev_l1")
                                .max_height(preview_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for (i, n) in tree.nodes.iter().enumerate() {
                                        let sel = state.preview_l1_idx == i;
                                        if draw_preview_item(
                                            ui,
                                            &n.label,
                                            sel,
                                            state.pill_style,
                                            pal,
                                        ) {
                                            state.preview_l1_idx = i;
                                            state.preview_l2_idx = 0;
                                        }
                                    }
                                });
                        });

                        // Column 2: Level 2 items for selected Level 1
                        ui.vertical(|ui| {
                            ui.set_width(col_w);
                            ui.label(
                                egui::RichText::new(tr("二级选项", "Level 2"))
                                    .size(11.0)
                                    .color(pal.text_weak),
                            );
                            let l2_list = tree.level2_for(state.preview_l1_idx);
                            egui::ScrollArea::vertical()
                                .id_salt("cdv_prev_l2")
                                .max_height(preview_h)
                                .auto_shrink([false, false])
                                .show(ui, |ui| {
                                    for (j, n2) in l2_list.iter().enumerate() {
                                        let sel = state.preview_l2_idx == j;
                                        if draw_preview_item(
                                            ui,
                                            &n2.label,
                                            sel,
                                            state.pill_style,
                                            pal,
                                        ) {
                                            state.preview_l2_idx = j;
                                        }
                                    }
                                });
                        });

                        // Column 3: Level 3 items (when 3-level)
                        if tree.levels >= 3 {
                            ui.vertical(|ui| {
                                ui.set_width(col_w);
                                ui.label(
                                    egui::RichText::new(tr("三级选项", "Level 3"))
                                        .size(11.0)
                                        .color(pal.text_weak),
                                );
                                let l3_list =
                                    tree.level3_for(state.preview_l1_idx, state.preview_l2_idx);
                                egui::ScrollArea::vertical()
                                    .id_salt("cdv_prev_l3")
                                    .max_height(preview_h)
                                    .auto_shrink([false, false])
                                    .show(ui, |ui| {
                                        if l3_list.is_empty() {
                                            ui.label(
                                                egui::RichText::new(tr("（无下级项）", "(No items)"))
                                                    .size(11.0)
                                                    .color(pal.text_muted),
                                            );
                                        } else {
                                            for item in l3_list {
                                                let _ = draw_preview_item(
                                                    ui,
                                                    item,
                                                    false,
                                                    state.pill_style,
                                                    pal,
                                                );
                                            }
                                        }
                                    });
                            });
                        }
                    });
                } else {
                    ui.label(
                        egui::RichText::new(tr("2. 交互层级预览", "2. Interactive Preview"))
                            .size(12.0)
                            .strong()
                            .color(pal.text),
                    );
                    let msg = state
                        .preview_error
                        .as_deref()
                        .unwrap_or("请先指定有效的数据源区域");
                    ui_kit::state_banner(ui, ui_kit::StateKind::Empty, tr("暂无预览", "No Preview"), msg);
                }
            });

        // ---- Card 3: Target Ranges, Helper Storage & Options ----
        ui_kit::dialog_card_frame(pal)
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.label(
                    egui::RichText::new(tr("3. 目标下拉区域与辅助数据存放", "3. Target Ranges & Helper Storage"))
                        .size(13.0)
                        .strong()
                        .color(pal.text),
                );

                ui.horizontal_wrapped(|ui| {
                    ui.label(egui::RichText::new(tr("目标表", "Target")).size(12.0));
                    if sheet_picker(ui, "cdv_dst_sheet", &mut state.target_sheet, wb, 120.0) {
                        dirty = true;
                    }
                    ui.label(egui::RichText::new(tr("一级", "L1")).size(12.0));
                    if ui_kit::pick_sheet_input(
                        ui, &mut state.target_l1_text, 142.0, "E2:E100",
                        ui_kit::PickField::CascadeFirst, Some(&mut state.target_sheet),
                    ).changed()
                    {
                        dirty = true;
                    }
                    ui.label(egui::RichText::new(tr("二级", "L2")).size(12.0));
                    if ui_kit::pick_sheet_input(
                        ui, &mut state.target_l2_text, 142.0, "F2:F100",
                        ui_kit::PickField::CascadeSecond, Some(&mut state.target_sheet),
                    ).changed()
                    {
                        dirty = true;
                    }
                    if state.level_count >= 3 {
                        ui.label(egui::RichText::new(tr("三级", "L3")).size(12.0));
                        if ui_kit::pick_sheet_input(
                            ui, &mut state.target_l3_text, 142.0, "G2:G100",
                            ui_kit::PickField::CascadeThird, Some(&mut state.target_sheet),
                        ).changed()
                        {
                            dirty = true;
                        }
                    }
                });

                if let Some(mode) = ui_kit::dialog_segmented_pills(
                    ui,
                    Some(state.helper_mode),
                    &[
                        (
                            HelperStorageMode::NewHiddenSheet,
                            tr("新建隐藏辅助表（推荐）", "New Hidden Sheet"),
                        ),
                        (
                            HelperStorageMode::NewVisibleSheet,
                            tr("新建可见辅助表", "New Visible Sheet"),
                        ),
                        (
                            HelperStorageMode::ExistingArea,
                            tr("指定表空闲区域", "Dedicated Sheet Area"),
                        ),
                    ],
                ) {
                    state.helper_mode = mode;
                    if matches!(
                        mode,
                        HelperStorageMode::NewHiddenSheet | HelperStorageMode::NewVisibleSheet
                    ) && state.helper_sheet_name.trim().is_empty()
                    {
                        state.helper_sheet_name = allocate_helper_sheet_name(wb, "联动数据");
                    }
                    dirty = true;
                }

                match state.helper_mode {
                    HelperStorageMode::NewHiddenSheet | HelperStorageMode::NewVisibleSheet => {
                        ui.horizontal(|ui| {
                            ui.label(
                                egui::RichText::new(tr("辅助工作表名称", "Helper Sheet Name"))
                                    .size(12.0),
                            );
                            if ui_kit::text_input_sized(
                                ui,
                                Some(egui::Id::new("cdv_helper_name")),
                                &mut state.helper_sheet_name,
                                "联动数据",
                                Vec2::new(180.0, 26.0),
                            )
                            .changed()
                            {
                                dirty = true;
                            }
                        });
                    }
                    HelperStorageMode::ExistingArea => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(egui::RichText::new(tr("存放表", "Sheet")).size(12.0));
                            if sheet_picker(
                                ui,
                                "cdv_helper_area_sheet",
                                &mut state.helper_area_sheet,
                                wb,
                                130.0,
                            ) {
                                dirty = true;
                            }
                            ui.label(egui::RichText::new(tr("起始格", "Start Cell")).size(12.0));
                            if ui_kit::pick_sheet_input(
                                ui, &mut state.helper_area_start, 136.0, "AA1",
                                ui_kit::PickField::CascadeHelper, Some(&mut state.helper_area_sheet),
                            ).changed()
                            {
                                dirty = true;
                            }
                            if ui
                                .checkbox(
                                    &mut state.allow_helper_overwrite,
                                    tr("允许覆盖已有内容", "Allow overwrite"),
                                )
                                .changed()
                            {
                                dirty = true;
                            }
                        });
                    }
                }

                ui.horizontal_wrapped(|ui| {
                    if ui
                        .checkbox(
                            &mut state.cascade_clear,
                            tr("上级变更时自动清空失效下级", "Auto-clear stale child cells on parent change"),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                    if ui
                        .checkbox(
                            &mut state.pill_style,
                            tr("启用选项彩色胶囊标签", "Enable colored option pills"),
                        )
                        .changed()
                    {
                        dirty = true;
                    }
                    if ui
                        .checkbox(&mut state.allow_blank, tr("忽略空值", "Ignore blank"))
                        .changed()
                    {
                        dirty = true;
                    }
                    if ui
                        .checkbox(&mut state.show_dropdown, tr("显示下拉箭头", "In-cell dropdown"))
                        .changed()
                    {
                        dirty = true;
                    }
                });

                if let Some(ref f) = state.preview_formulas {
                    let mut text = format!(
                        "生成规则（{} 个定义名称，辅助区 {} 列 × {} 行，兼容 Excel/WPS）：\n一级: {}    二级: {}",
                        f.defined_name_count,
                        f.helper_cols_needed,
                        f.helper_rows_needed,
                        f.level1_formula,
                        f.level2_formula,
                    );
                    if let Some(ref f3) = f.level3_formula {
                        text.push_str(&format!("\n三级: {f3}"));
                    }
                    ui.label(egui::RichText::new(text).size(11.0).color(pal.text_weak));
                }
            });

        if let Some(ref err) = state.submit_error.as_ref().or(state.preview_error.as_ref()) {
            ui_kit::state_banner(ui, ui_kit::StateKind::Error, tr("配置校验提示", "Validation Notice"), err);
        }

        let can_apply =
            !in_collab_room && state.preview_tree.is_some() && state.preview_formulas.is_some();
        let (ok, cancel) = ui_kit::footer_ok_cancel(
            ui,
            tr("应用联动下拉", "Apply Cascade"),
            can_apply,
            tr("取消", "Cancel"),
        );
        apply_clicked = ok;
        cancel_clicked = cancel;
    });

    if dirty {
        refresh_preview(state, wb);
    }

    if cancel_clicked || !open {
        return CascadeWizardAction::Close;
    }

    if apply_clicked && !in_collab_room {
        refresh_preview(state, wb);
        if let Some(ref tree) = state.preview_tree {
            match build_apply_options(state).and_then(|opts| plan_cascade_validation(wb, tree, &opts))
            {
                Ok((intent, preview)) => {
                    return CascadeWizardAction::Apply { intent, preview };
                }
                Err(err) => {
                    state.submit_error = Some(err);
                }
            }
        }
    }

    CascadeWizardAction::None
}

fn draw_preview_item(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    pill_style: bool,
    pal: theme::ThemePalette,
) -> bool {
    if !pill_style {
        return ui_kit::selectable_item(ui, selected, label).clicked();
    }
    let w = ui.available_width().max(80.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(w, 24.0), Sense::click());
    if selected {
        ui.painter().rect_filled(rect, 4.0, pal.accent_tint);
    } else if resp.hovered() {
        ui.painter().rect_filled(rect, 4.0, pal.hover);
    }
    option_pills::paint_dropdown_pill(
        ui.painter(),
        Pos2::new(rect.left() + 4.0, rect.center().y),
        (rect.width() - 8.0).max(20.0),
        rect.height(),
        label,
        option_pills::default_pill_accent(label),
        pal,
        rect.intersect(ui.clip_rect()),
    );
    resp.clicked()
}
