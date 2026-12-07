//! 数据工具与条件格式规则管理弹窗（条件格式管理器 / 排序提醒 / 多级排序与分列）。
//!
//! 本模块采用纯 `Ctx -> Vec<Action>` 动作返回模式，生产代码严禁出现应用外壳类型，
//! 不直接写回工作簿或撤销栈，所有规则/排序/分列执行均由宿主按返回动作派发。

use std::collections::BTreeSet;

use eframe::egui::{self, Align2, Color32, FontId, Stroke};
use sheetcore::model::{Workbook, cell_name, col_label};

use crate::{DataDlg, SortWarnAction, SortWarnDlg, icons, parse_a1_ref, parse_col_modes, theme, ui_kit};

// ============================================================================
// 1. Conditional Formatting Manager Dialog
// ============================================================================

/// 条件格式规则管理器的最小只读视图与开关。
pub(crate) struct CfManagerCtx<'a> {
    pub(crate) open: &'a mut bool,
    pub(crate) sheet_id: u64,
    pub(crate) blocks: &'a [sheetcore::cf::CfBlock],
    pub(crate) unknown_ext: bool,
    pub(crate) dxf_unsupported: bool,
}

/// 条件格式规则管理器向宿主返回的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CfManagerAction {
    NewRule,
    ClearSelection,
    ClearAll,
    EditRule { block_idx: usize, rule_idx: usize },
    ToggleStop { block_idx: usize, rule_idx: usize, stop: bool },
    ApplyRange { block_idx: usize, sqref: String },
    DeleteRule { block_idx: usize, rule_idx: usize },
    MoveBlockUp(usize),
    MoveBlockDown(usize),
    GotoRect((u32, u32, u32, u32)),
}

/// 格式化条件格式规则块的应用区域文本（如 `"A1:B10 D1:D5"`）。
pub(crate) fn format_cf_block_ranges(ranges: &[(u32, u32, u32, u32)]) -> String {
    ranges
        .iter()
        .map(|(r1, c1, r2, c2)| format!("{}{}:{}{}", col_label(*c1), r1 + 1, col_label(*c2), r2 + 1))
        .collect::<Vec<_>>()
        .join(" ")
}

fn describe_cf_kind(kind: &sheetcore::cf::CfKind) -> String {
    if !crate::i18n::is_en() {
        return kind.describe();
    }
    use sheetcore::cf::{CfKind, CfOp, TextOp, TimePeriod};
    match kind {
        CfKind::CellIs { op, a, b, .. } => match op {
            CfOp::Less => format!("Less Than {a}"),
            CfOp::LessEq => format!("Less Than or Equal to {a}"),
            CfOp::Equal => format!("Equal to {a}"),
            CfOp::NotEqual => format!("Not Equal to {a}"),
            CfOp::GreaterEq => format!("Greater Than or Equal to {a}"),
            CfOp::Greater => format!("Greater Than {a}"),
            CfOp::Between => format!("Between {a} and {b}"),
            CfOp::NotBetween => format!("Not Between {a} and {b}"),
        },
        CfKind::Text { contains, .. } => format!("Text Contains \"{contains}\""),
        CfKind::TextMatch { op, text, .. } => match op {
            TextOp::Contains => format!("Text Contains \"{text}\""),
            TextOp::NotContains => format!("Text Does Not Contain \"{text}\""),
            TextOp::BeginsWith => format!("Begins With \"{text}\""),
            TextOp::EndsWith => format!("Ends With \"{text}\""),
        },
        CfKind::TimePeriod { period, .. } => {
            let lbl = match period {
                TimePeriod::Today => "Today",
                TimePeriod::Yesterday => "Yesterday",
                TimePeriod::Tomorrow => "Tomorrow",
                TimePeriod::Last7Days => "In the Last 7 Days",
                TimePeriod::ThisWeek => "This Week",
                TimePeriod::LastWeek => "Last Week",
                TimePeriod::NextWeek => "Next Week",
                TimePeriod::ThisMonth => "This Month",
                TimePeriod::LastMonth => "Last Month",
                TimePeriod::NextMonth => "Next Month",
            };
            format!("Date Occurring: {lbl}")
        }
        CfKind::Blanks { blank, .. } => if *blank { "Blanks" } else { "No Blanks" }.into(),
        CfKind::Errors { error, .. } => if *error { "Errors" } else { "No Errors" }.into(),
        CfKind::Dup { unique, .. } => {
            if *unique { "Unique Values" } else { "Duplicate Values" }.into()
        }
        CfKind::Top { top, n, percent, .. } => {
            let dir = if *top { "Top" } else { "Bottom" };
            if *percent {
                format!("{dir} {n}%")
            } else {
                format!("{dir} {n}")
            }
        }
        CfKind::Avg { above, .. } => {
            if *above { "Above Average" } else { "Below Average" }.into()
        }
        CfKind::Expr { formula, .. } => format!("Formula: {formula}"),
        CfKind::Scale { points } => format!("{}-Color Scale", points.len()),
        CfKind::Bar { show_value, .. } => {
            if *show_value { "Data Bar" } else { "Data Bar (Bar Only)" }.into()
        }
        CfKind::IconSet { set, reverse, show_value, .. } => {
            let mut s = format!("Icon Set: {}", crate::wps_menus::cf_icon_set_label(set));
            if *reverse {
                s.push_str(" (Reversed)");
            }
            if !*show_value {
                s.push_str(" (Icon Only)");
            }
            s
        }
    }
}

/// 渲染条件格式规则管理器窗口并返回待派发动作。
pub(crate) fn show_cf_manager(
    ctx: &egui::Context,
    state: &mut CfManagerCtx<'_>,
) -> Vec<CfManagerAction> {
    let mut actions = Vec::new();
    if !*state.open {
        return actions;
    }
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut del: Option<(usize, usize)> = None;
    let mut edit_req: Option<(usize, usize)> = None;
    let mut toggle_stop: Option<(usize, usize, bool)> = None;
    let mut range_apply: Option<(usize, String)> = None;
    let mut up: Option<usize> = None;
    let mut down: Option<usize> = None;
    let mut goto: Option<(u32, u32, u32, u32)> = None;
    let mut want_new = false;
    let mut want_clear_sel = false;
    let mut want_clear_all = false;
    let win_w = if en { 620.0_f32 } else { 560.0_f32 };

    ui_kit::window(ctx, tr("条件格式规则管理器", "Conditional Formatting Rules Manager"), win_w)
        .open(&mut open)
        .default_width(win_w)
        .show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().interact_size.y = 32.0;
                if ui_kit::primary_button(ui, tr("新建规则", "New Rule")).clicked() {
                    want_new = true;
                }
                if ui
                    .add_enabled(
                        !state.blocks.is_empty(),
                        egui::Button::new(tr("清除选区规则", "Clear Rules from Selection")),
                    )
                    .clicked()
                {
                    want_clear_sel = true;
                }
                if ui
                    .add_enabled(
                        !state.blocks.is_empty(),
                        egui::Button::new(tr("清除整表规则", "Clear Rules from Sheet")),
                    )
                    .clicked()
                {
                    want_clear_all = true;
                }
            });
            ui.separator();
            if state.dxf_unsupported {
                ui.label(
                    egui::RichText::new(tr(
                        "注意：差异格式含未建模的边框方向（对角/内部/起止边），保存会丢掉这些边，无法无损编辑。",
                        "Note: Differential formatting contains unmodeled border sides (diagonal/inside/start-end). Saving may drop those borders.",
                    ))
                    .color(theme::palette().warn_fg),
                );
                ui.separator();
            }
            if state.unknown_ext {
                ui.label(
                    egui::RichText::new(tr(
                        "注意：此表含高级扩展条件格式，保存时可能无法完整保留，请谨慎编辑。",
                        "Note: This sheet contains advanced conditional formatting extensions that may not be fully preserved on save. Edit with caution.",
                    ))
                    .color(theme::palette().warn_fg),
                );
                ui.separator();
            }
            if state.blocks.is_empty() {
                ui.label(tr(
                    "当前工作表没有条件格式规则。",
                    "No conditional formatting rules on this worksheet.",
                ));
            }
            ui_kit::style_list_scrollbar(ui);
            egui::ScrollArea::vertical()
                .id_salt("cf_mgr_scroll")
                .max_height(420.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (bi, blk) in state.blocks.iter().enumerate() {
                        let range_text = format_cf_block_ranges(&blk.ranges);
                        let mem_id = egui::Id::new(("cf_mgr_sqref", state.sheet_id, bi, &range_text));
                        let mut edit_sqref: String = ui.memory_mut(|m| {
                            m.data
                                .get_temp_mut_or_insert_with(mem_id, || range_text.clone())
                                .clone()
                        });
                        ui.horizontal_wrapped(|ui| {
                            let label = ui.label(
                                egui::RichText::new(tr("应用于", "Applies to"))
                                    .color(theme::palette().text_weak),
                            );
                            let resp = ui
                                .add(
                                    egui::TextEdit::singleline(&mut edit_sqref)
                                        .desired_width(170.0),
                                )
                                .labelled_by(label.id);
                            if resp.changed() {
                                ui.memory_mut(|m| m.data.insert_temp(mem_id, edit_sqref.clone()));
                            }
                            if edit_sqref.trim() != range_text
                                && ui.button(tr("应用区域", "Apply Range")).clicked()
                            {
                                range_apply = Some((bi, edit_sqref.clone()));
                            }
                            if ui.button(tr("定位", "Go To")).clicked() {
                                if let Some(r) = blk.ranges.first() {
                                    goto = Some(*r);
                                }
                            }
                            if ui
                                .add_enabled(bi > 0, egui::Button::new(tr("上移", "Move Up")))
                                .clicked()
                            {
                                up = Some(bi);
                            }
                            if ui
                                .add_enabled(
                                    bi + 1 < state.blocks.len(),
                                    egui::Button::new(tr("下移", "Move Down")),
                                )
                                .clicked()
                            {
                                down = Some(bi);
                            }
                        });
                        for (ri, rule) in blk.rules.iter().enumerate() {
                            ui.add(
                                egui::Label::new(format!(
                                    "[{}] {}",
                                    rule.priority,
                                    describe_cf_kind(&rule.kind)
                                ))
                                .wrap(),
                            );
                            ui.horizontal_wrapped(|ui| {
                                let mut stop_v = rule.stop;
                                if ui.checkbox(&mut stop_v, tr("命中即停", "Stop If True")).changed() {
                                    toggle_stop = Some((bi, ri, stop_v));
                                }
                                if ui.button(tr("编辑", "Edit Rule")).clicked() {
                                    edit_req = Some((bi, ri));
                                }
                                if ui.button(tr("删除", "Delete Rule")).clicked() {
                                    del = Some((bi, ri));
                                }
                            });
                        }
                        if bi + 1 < state.blocks.len() {
                            ui.separator();
                        }
                    }
                });
            if ui_kit::footer_close(ui, tr("关闭", "Close")) {
                open = false;
            }
        });

    if want_new {
        actions.push(CfManagerAction::NewRule);
    }
    if want_clear_sel {
        actions.push(CfManagerAction::ClearSelection);
    }
    if want_clear_all {
        actions.push(CfManagerAction::ClearAll);
    }
    if let Some((block_idx, rule_idx)) = edit_req {
        actions.push(CfManagerAction::EditRule { block_idx, rule_idx });
    }
    if let Some((block_idx, rule_idx, stop)) = toggle_stop {
        actions.push(CfManagerAction::ToggleStop {
            block_idx,
            rule_idx,
            stop,
        });
    }
    if let Some((block_idx, sqref)) = range_apply {
        actions.push(CfManagerAction::ApplyRange { block_idx, sqref });
    }
    if let Some((block_idx, rule_idx)) = del {
        actions.push(CfManagerAction::DeleteRule { block_idx, rule_idx });
    }
    if let Some(bi) = up {
        actions.push(CfManagerAction::MoveBlockUp(bi));
    }
    if let Some(bi) = down {
        actions.push(CfManagerAction::MoveBlockDown(bi));
    }
    if let Some(rect) = goto {
        actions.push(CfManagerAction::GotoRect(rect));
    }
    *state.open = open;
    actions
}

// ============================================================================
// 2. Sort Expand-Warning Dialog
// ============================================================================

/// 排序提醒弹窗的动作结果。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SortWarnDialogAction {
    KeepOpen,
    Close,
    Apply,
}

/// 渲染「排序提醒」弹窗（扩展选定区域 vs 仅排序当前选区）。
pub(crate) fn show_sort_warn_dialog(
    ctx: &egui::Context,
    dlg: &mut SortWarnDlg,
) -> SortWarnDialogAction {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut run = false;
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        open = false;
    }
    let (er1, ec1, er2, ec2) = dlg.expanded_rect;
    let (cr1, cc1, cr2, cc2) = dlg.current_rect;
    let expand_range = format!("{}:{}", cell_name(er1, ec1), cell_name(er2, ec2));
    let cur_range = format!("{}:{}", cell_name(cr1, cc1), cell_name(cr2, cc2));
    let primary_lbl = if matches!(dlg.action, SortWarnAction::Multi { .. }) {
        tr("确定", "OK")
    } else {
        tr("排序", "Sort")
    };
    let win_w = if en { 460.0_f32 } else { 420.0_f32 };
    ui_kit::window(ctx, tr("排序提醒", "Sort Warning"), win_w)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            ui.label(tr(
                "在所选区域周围发现相邻数据。由于未选定这些数据，它们不会随当前选区一起重排。您希望如何操作？",
                "Data next to your selection was found. Since you have not selected this data, it will not be sorted. What do you want to do?",
            ));
            ui.add_space(6.0);
            ui.radio_value(
                &mut dlg.expand,
                true,
                if en {
                    format!("Expand the selection ({expand_range}, recommended)")
                } else {
                    format!("扩展选定区域（{expand_range}，推荐：整行联动）")
                },
            );
            ui.radio_value(
                &mut dlg.expand,
                false,
                if en {
                    format!("Continue with the current selection ({cur_range} only)")
                } else {
                    format!("以当前选定区域排序（仅 {cur_range}）")
                },
            );
            ui.add_space(4.0);
            let (ok, cancel) = ui_kit::footer_ok_cancel(ui, primary_lbl, true, tr("取消", "Cancel"));
            if ok {
                run = true;
            }
            if cancel {
                open = false;
            }
        });
    if run {
        SortWarnDialogAction::Apply
    } else if open {
        SortWarnDialogAction::KeepOpen
    } else {
        SortWarnDialogAction::Close
    }
}

// ============================================================================
// 3. Multi-Level Sort & Text-to-Columns Dialog
// ============================================================================

/// 多级排序 / 分列弹窗的窄渲染上下文。
pub(crate) struct DataDialogCtx<'a> {
    pub(crate) dlg: &'a mut DataDlg,
    pub(crate) wb: &'a Workbook,
    pub(crate) sheet_idx: usize,
    pub(crate) sel: (u32, u32),
    pub(crate) sel_rect: (u32, u32, u32, u32),
}

/// 多级排序 / 分列弹窗返回的动作。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DataDialogAction {
    KeepOpen,
    Close,
    RunSort,
    RunSplit,
}

fn parse_cell_addr(s: &str) -> Option<(u32, u32)> {
    parse_a1_ref(s.trim().trim_start_matches('$').replace('$', "").as_str())
}

fn parse_col_modes_preview(s: &str) -> Option<Vec<sheetcore::data_tools::ColMode>> {
    if let Some(modes) = parse_col_modes(s) {
        return Some(modes);
    }
    use sheetcore::data_tools::ColMode;
    let mut out = Vec::new();
    for part in s.split([',', '，']).map(|x| x.trim()).filter(|x| !x.is_empty()) {
        out.push(match part.to_ascii_lowercase().as_str() {
            "general" | "常规" | "常规格式" => ColMode::General,
            "text" | "文本" => ColMode::Text,
            "date" | "日期" => ColMode::Date,
            "skip" | "跳过" | "不导入" => ColMode::Skip,
            _ => return None,
        });
    }
    if out.is_empty() { None } else { Some(out) }
}

/// 格式化排序列标题文本（若勾选包含标题且首行非空，则附加合并格归属标题）。
pub(crate) fn sort_column_label(
    wb: &Workbook,
    sheet_idx: usize,
    header_label_row: Option<u32>,
    col_idx: u32,
) -> String {
    let en = crate::i18n::is_en();
    if let Some(hr) = header_label_row {
        let sh = wb.sheet(sheet_idx);
        let (sr, sc) = sh
            .merges
            .iter()
            .find(|&&(mr1, mc1, mr2, mc2)| {
                hr >= mr1 && hr <= mr2 && col_idx >= mc1 && col_idx <= mc2
            })
            .map(|&(mr1, mc1, _, _)| (mr1, mc1))
            .unwrap_or((hr, col_idx));
        let name = wb.display_cell(sheet_idx, sr, sc);
        let name = name.trim();
        if name.is_empty() {
            if en {
                format!("Column {}", col_label(col_idx))
            } else {
                format!("{} 列", col_label(col_idx))
            }
        } else if en {
            format!("Column {} ({})", col_label(col_idx), name)
        } else {
            format!("{} 列（{}）", col_label(col_idx), name)
        }
    } else if en {
        format!("Column {}", col_label(col_idx))
    } else {
        format!("{} 列", col_label(col_idx))
    }
}

/// 渲染「多级排序」/「分列」弹窗并返回待派发动作。
pub(crate) fn show_data_dialog(
    ctx: &egui::Context,
    state: &mut DataDialogCtx<'_>,
) -> DataDialogAction {
    let en = crate::i18n::is_en();
    let tr = crate::i18n::pick;
    let mut open = true;
    let mut run = false;
    if ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
        open = false;
    }
    let title = if state.dlg.tab == 0 {
        tr("多级排序", "Custom Sort")
    } else {
        tr("分列", "Text to Columns")
    };
    let header_label_row = if state.dlg.tab == 0 && state.dlg.header {
        let sh = state.wb.sheet(state.sheet_idx);
        let rect = sheetcore::data_tools::record_move_bounds(sh, state.sel_rect)
            .unwrap_or(state.sel_rect);
        let skip = sheetcore::sort_filter::sort_header_rows(sh, rect);
        Some(rect.0.saturating_add(skip.saturating_sub(1)))
    } else {
        None
    };

    let win_w = if en { 480.0_f32 } else { 420.0_f32 };
    ui_kit::window(ctx, title, win_w)
        .collapsible(false)
        .resizable(false)
        .open(&mut open)
        .show(ctx, |ui| {
            let dlg = &mut *state.dlg;
            if dlg.tab == 0 {
                ui.checkbox(&mut dlg.header, tr("数据包含标题", "My data has headers"));
                ui.checkbox(
                    &mut dlg.sort_by_row,
                    tr(
                        "按行排序（以光标所在行为关键字，重排各列）",
                        "Sort left to right (use the active row as the sort key)",
                    ),
                );
                if dlg.sort_by_row {
                    ui.label(
                        egui::RichText::new(tr(
                            "Excel 里关键字行在「选项→按行排序」里选；这里用光标所在行代替",
                            "Uses the active row as the key row (equivalent to Excel's Sort Options → Sort left to right).",
                        ))
                        .weak(),
                    );
                }
                ui.separator();
                ui.label(tr(
                    "按从上到下的顺序比较，可调级别：",
                    "Sort priority from top to bottom (use arrows to reorder):",
                ));
                let mut up: Option<usize> = None;
                let mut down: Option<usize> = None;
                let ord_w = if en { 104.0_f32 } else { 76.0_f32 };
                egui::ScrollArea::vertical()
                    .id_salt("sort_keys_scroll")
                    .max_height(240.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for i in 0..dlg.keys.len() {
                            let (c, asc, on) = &mut dlg.keys[i];
                            let cid = *c;
                            let mut is_on = *on;
                            let mut is_asc = *asc;
                            let col_text = sort_column_label(
                                state.wb,
                                state.sheet_idx,
                                header_label_row,
                                cid,
                            );
                            ui.horizontal(|ui| {
                                ui.checkbox(&mut is_on, col_text);
                                ui_kit::combo_box(
                                    ui,
                                    ("ord", cid),
                                    &mut is_asc,
                                    &[
                                        (true, tr("升序", "Ascending")),
                                        (false, tr("降序", "Descending")),
                                    ],
                                    ord_w,
                                );
                                if ui
                                    .add_enabled(is_on && i > 0, egui::Button::new("↑").small())
                                    .clicked()
                                {
                                    up = Some(i);
                                }
                                if ui
                                    .add_enabled(
                                        is_on && i + 1 < dlg.keys.len(),
                                        egui::Button::new("↓").small(),
                                    )
                                    .clicked()
                                {
                                    down = Some(i);
                                }
                            });
                            dlg.keys[i] = (cid, is_asc, is_on);
                        }
                    });
                if let Some(i) = up {
                    dlg.keys.swap(i, i - 1);
                }
                if let Some(i) = down {
                    dlg.keys.swap(i, i + 1);
                }
                ui.horizontal(|ui| {
                    ui.label(tr("排序依据", "Sort On"));
                    let sort_mode_label = match dlg.sort_mode {
                        1 => tr("中文拼音", "Chinese Pinyin"),
                        2 => tr("自定义序列", "Custom List"),
                        3 => tr("中文笔画", "Chinese Stroke"),
                        4 => tr("按填充色", "Cell Color"),
                        5 => tr("按字体色", "Font Color"),
                        6 => tr("按单元格图标", "Cell Icon"),
                        _ => tr("字典序", "Values (A-Z)"),
                    };
                    let mode_w = if en { 142.0_f32 } else { 112.0_f32 };
                    let mode_row_w = if en { 130.0_f32 } else { 100.0_f32 };
                    let _ = ui_kit::combo_box_custom(ui, "sortmode", sort_mode_label, mode_w, |ui, close| {
                        for (val, lbl, tip) in [
                            (0u8, tr("字典序", "Values (A-Z)"), None),
                            (1, tr("中文拼音", "Chinese Pinyin"), None),
                            (2, tr("自定义序列", "Custom List"), None),
                            (
                                3,
                                tr("中文笔画", "Chinese Stroke"),
                                Some(tr(
                                    "按汉字笔画数顺序排列；未收录字符自动按拼音排序",
                                    "Sort by Chinese character stroke count; unlisted characters fall back to Pinyin.",
                                )),
                            ),
                            (4, tr("按填充色", "Cell Color"), None),
                            (5, tr("按字体色", "Font Color"), None),
                            (6, tr("按单元格图标", "Cell Icon"), None),
                        ] {
                            let mut row = ui_kit::combo_option_row(ui, lbl, dlg.sort_mode == val, mode_row_w);
                            if let Some(t) = tip {
                                row = row.on_hover_text(t);
                            }
                            if row.clicked() {
                                dlg.sort_mode = val;
                                *close = true;
                            }
                        }
                    });
                    ui.checkbox(&mut dlg.case_sensitive, tr("区分大小写", "Case sensitive"));
                });
                if dlg.sort_mode == 2 {
                    ui.horizontal(|ui| {
                        ui.label(tr("序列", "Order"));
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut dlg.custom)
                                .desired_width(220.0)
                                .hint_text(tr("高,中,低", "High,Medium,Low")),
                        );
                        ui_kit::autofocus(ui, &r);
                    });
                    ui.label(
                        egui::RichText::new(tr(
                            "序列里的项按书写顺序排，不在序列里的排在后面",
                            "Items in the list sort in the entered order; other values follow after.",
                        ))
                        .weak(),
                    );
                } else if dlg.sort_mode == 6 {
                    let rect = state.sel_rect;
                    let mut choices = BTreeSet::new();
                    let cf = &state.wb.sheet(state.sheet_idx).cf;
                    for block in &cf.blocks {
                        if !block.ranges.iter().any(|&(r1, c1, r2, c2)| {
                            r1 <= rect.2 && r2 >= rect.0 && c1 <= rect.3 && c2 >= rect.1
                        }) {
                            continue;
                        }
                        for rule in &block.rules {
                            if let sheetcore::cf::CfKind::IconSet { set, .. } = &rule.kind
                                && let Some((_, levels)) = sheetcore::cf::IconMark::from_set(set)
                            {
                                choices.extend((0..levels).map(|i| (set.clone(), i)));
                            }
                        }
                    }
                    if choices.is_empty() {
                        ui.label(tr(
                            "选区没有条件格式图标",
                            "No conditional formatting icons in the selection.",
                        ));
                    } else {
                        if dlg.sort_icon.as_ref().is_none_or(|v| !choices.contains(v)) {
                            dlg.sort_icon = choices.first().cloned();
                        }
                        ui.horizontal_wrapped(|ui| {
                            for (set, level) in choices {
                                let (style, levels) =
                                    sheetcore::cf::IconMark::from_set(&set).unwrap();
                                let mark = sheetcore::cf::IconMark {
                                    style,
                                    levels,
                                    idx: level,
                                    show_value: true,
                                    rule: (0, 0),
                                };
                                let active = dlg.sort_icon.as_ref() == Some(&(set.clone(), level));
                                let tip = if en {
                                    format!(
                                        "{} · Level {}",
                                        crate::wps_menus::cf_icon_set_label(&set),
                                        level + 1
                                    )
                                } else {
                                    format!(
                                        "{} · 第 {} 档",
                                        crate::wps_menus::cf_icon_set_label(&set),
                                        level + 1
                                    )
                                };
                                let button = ui
                                    .add_sized([27., 25.], egui::Button::new("").selected(active))
                                    .on_hover_text(tip);
                                icons::draw_icon(ui.painter(), button.rect, &mark);
                                if button.clicked() {
                                    dlg.sort_icon = Some((set, level));
                                }
                            }
                        });
                    }
                } else if matches!(dlg.sort_mode, 4 | 5) {
                    // 收集当前主排序列出现过的唯一填充色/字体色供点选置顶
                    let primary_col = dlg
                        .keys
                        .iter()
                        .find(|(_, _, on)| *on)
                        .map(|(c, _, _)| *c)
                        .unwrap_or(state.sel.1);
                    let (r1, _, r2, _) = state.sel_rect;
                    let mut meta = sheetcore::sort_filter::collect_column_dates_and_colors(
                        state.wb.sheet(state.sheet_idx),
                        &state.wb.styles,
                        state.wb.date_system,
                        (r1, primary_col, r2.min(r1 + 5_000), primary_col),
                        primary_col,
                    );
                    let cf = &state.wb.sheet(state.sheet_idx).cf;
                    for dxf in &cf.dxfs {
                        if let Some(fill) = dxf.fill && !meta.fill_colors.contains(&Some(fill)) {
                            meta.fill_colors.push(Some(fill));
                        }
                        if let Some(color) = dxf.color && !meta.font_colors.contains(&color) {
                            meta.font_colors.push(color);
                        }
                    }
                    ui.horizontal_wrapped(|ui| {
                        ui.label(if dlg.sort_mode == 4 {
                            tr("排序填充色", "Sort Fill Color")
                        } else {
                            tr("排序字体色", "Sort Font Color")
                        });
                        let mut custom = dlg.sort_color_rgb.unwrap_or([255; 3]);
                        if ui
                            .color_edit_button_srgb(&mut custom)
                            .on_hover_text(tr("指定颜色", "Pick color"))
                            .changed()
                        {
                            dlg.sort_color_rgb = Some(custom);
                        }
                        if dlg.sort_mode == 4 {
                            for &fill in &meta.fill_colors {
                                let active = dlg.sort_color_rgb == fill;
                                let (sw, resp) = ui.allocate_exact_size(
                                    egui::vec2(20.0, 18.0),
                                    egui::Sense::click(),
                                );
                                let bg = fill
                                    .map(|[r, g, b]| Color32::from_rgb(r, g, b))
                                    .unwrap_or(Color32::WHITE);
                                ui.painter().rect_filled(sw, 2.0, bg);
                                ui.painter().rect_stroke(
                                    sw,
                                    2.0,
                                    Stroke::new(
                                        if active { 2.0_f32 } else { 1.0_f32 },
                                        if active {
                                            theme::palette().accent
                                        } else {
                                            theme::palette().card_border
                                        },
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                if resp.clicked() {
                                    dlg.sort_color_rgb = fill;
                                }
                            }
                        } else {
                            for &fc in &meta.font_colors {
                                let active = dlg.sort_color_rgb == Some(fc);
                                let (sw, resp) = ui.allocate_exact_size(
                                    egui::vec2(20.0, 18.0),
                                    egui::Sense::click(),
                                );
                                ui.painter().rect_filled(sw, 2.0, Color32::WHITE);
                                ui.painter().text(
                                    sw.center(),
                                    Align2::CENTER_CENTER,
                                    "A",
                                    FontId::proportional(11.0),
                                    Color32::from_rgb(fc[0], fc[1], fc[2]),
                                );
                                ui.painter().rect_stroke(
                                    sw,
                                    2.0,
                                    Stroke::new(
                                        if active { 2.0_f32 } else { 1.0_f32 },
                                        if active {
                                            theme::palette().accent
                                        } else {
                                            theme::palette().card_border
                                        },
                                    ),
                                    egui::StrokeKind::Inside,
                                );
                                if resp.clicked() {
                                    dlg.sort_color_rgb = Some(fc);
                                }
                            }
                        }
                    });
                }
            } else {
                ui.horizontal(|ui| {
                    ui.radio_value(&mut dlg.split_fixed, false, tr("按分隔符", "Delimited"));
                    ui.radio_value(&mut dlg.split_fixed, true, tr("按固定宽度", "Fixed width"));
                });
                if dlg.split_fixed {
                    ui.horizontal(|ui| {
                        ui.label(tr("每列字符数", "Column widths"));
                        let r = ui.add(
                            egui::TextEdit::singleline(&mut dlg.widths)
                                .desired_width(140.0)
                                .hint_text("10,20,15"),
                        );
                        ui_kit::autofocus(ui, &r);
                    });
                    ui.label(
                        egui::RichText::new(tr(
                            "从选中列左边开始按字符数切，剩余部分留在最后一列",
                            "Split from the left by character counts; remaining text stays in the last column.",
                        ))
                        .weak(),
                    );
                } else {
                    ui.horizontal(|ui| {
                        ui.label(tr("主分隔符", "Delimiter"));
                        let r = ui.add(egui::TextEdit::singleline(&mut dlg.delim).desired_width(48.0));
                        ui_kit::autofocus(ui, &r);
                        ui.label(tr("附加分隔符", "Extra delimiters"));
                        ui.add(
                            egui::TextEdit::singleline(&mut dlg.extra_delims)
                                .desired_width(if en { 104.0_f32 } else { 90.0_f32 })
                                .hint_text(tr("如 ;|空格", "e.g. ;| or space")),
                        );
                    });
                    ui.horizontal(|ui| {
                        for (lbl, ch) in [
                            (tr("制表符", "Tab"), '\t'),
                            (tr("分号", "Semicolon"), ';'),
                            (tr("逗号", "Comma"), ','),
                            (tr("空格", "Space"), ' '),
                        ] {
                            let mut on =
                                dlg.delim.contains(ch) || dlg.extra_delims.contains(ch);
                            if ui.checkbox(&mut on, lbl).changed() {
                                if on {
                                    if !dlg.delim.contains(ch) && !dlg.extra_delims.contains(ch) {
                                        if dlg.delim.is_empty() {
                                            dlg.delim.push(ch);
                                        } else {
                                            dlg.extra_delims.push(ch);
                                        }
                                    }
                                } else {
                                    dlg.delim.retain(|c| c != ch);
                                    dlg.extra_delims.retain(|c| c != ch);
                                    if dlg.delim.is_empty() {
                                        if let Some(first) = dlg.extra_delims.chars().next() {
                                            dlg.delim.push(first);
                                            dlg.extra_delims.remove(0);
                                        }
                                    }
                                }
                            }
                        }
                    });
                    ui.checkbox(
                        &mut dlg.quote,
                        tr(
                            "引号内的分隔符不拆（\"\" 表示一个引号）",
                            "Ignore delimiters inside quotes (\"\" escapes a quote)",
                        ),
                    );
                    ui.checkbox(
                        &mut dlg.merge_consecutive,
                        tr(
                            "连续分隔符当一个（多个空格不产生空列）",
                            "Treat consecutive delimiters as one",
                        ),
                    );
                }
                ui.horizontal(|ui| {
                    ui.label(tr("目标区域", "Destination"));
                    ui.add(
                        egui::TextEdit::singleline(&mut dlg.destination)
                            .desired_width(if en { 104.0_f32 } else { 90.0_f32 })
                            .hint_text(tr("留空=原位", "Blank = in place")),
                    );
                    ui.label(tr("列格式", "Column formats"));
                    ui.add(
                        egui::TextEdit::singleline(&mut dlg.col_modes)
                            .desired_width(if en { 154.0_f32 } else { 140.0_f32 })
                            .hint_text(tr("常规,文本,日期,跳过", "General,Text,Date,Skip")),
                    );
                });
                ui.label(
                    egui::RichText::new(tr(
                        "按列从左到右写：常规 / 文本 / 日期 / 跳过（跳过=该列不导入，后面的列左移）",
                        "Left-to-right formats: General / Text / Date / Skip (Skip omits the column).",
                    ))
                    .weak(),
                );
                ui.checkbox(
                    &mut dlg.detect_types,
                    tr(
                        "识别数字/日期（前导零保留为文本）",
                        "Detect numbers & dates (preserve leading zeros as text)",
                    ),
                );
                let (r1, c1, _, _) = state.sel_rect;
                let sample = state.wb.display_cell(state.sheet_idx, r1, c1);
                let has_delim = !dlg.delim.is_empty() || !dlg.extra_delims.is_empty();
                if !dlg.split_fixed && !has_delim {
                    ui.label(
                        egui::RichText::new(tr(
                            "请至少勾选或输入一个分隔符。",
                            "Select or enter at least one delimiter.",
                        ))
                        .color(theme::palette().warn_fg),
                    );
                } else if !sample.is_empty() {
                    let fixed = if dlg.split_fixed {
                        sheetcore::data_tools::parse_fixed_widths(&dlg.widths)
                    } else {
                        None
                    };
                    let opts = sheetcore::data_tools::SplitOpts {
                        delim: dlg.delim.chars().next().unwrap_or(','),
                        extra_delims: dlg.extra_delims.chars().collect(),
                        destination: parse_cell_addr(dlg.destination.trim()),
                        merge_consecutive: dlg.merge_consecutive && fixed.is_none(),
                        quote: dlg.quote && fixed.is_none(),
                        detect_types: dlg.detect_types,
                        date_system: state.wb.date_system,
                        fixed_widths: fixed,
                        col_modes: parse_col_modes_preview(&dlg.col_modes),
                    };
                    let fields = sheetcore::data_tools::split_fields(&sample, &opts);
                    ui.label(
                        egui::RichText::new(if en {
                            format!("Preview: {} → {}", sample, fields.join(" | "))
                        } else {
                            format!("预览：{} → {}", sample, fields.join(" | "))
                        })
                        .weak(),
                    );
                }
            }
            let can_run = dlg.tab == 0
                || dlg.split_fixed
                || !dlg.delim.is_empty()
                || !dlg.extra_delims.is_empty();
            let ok_lbl = if dlg.tab == 0 {
                tr("执行", "OK")
            } else {
                tr("执行", "Finish")
            };
            let (ok, cancel) = ui_kit::footer_ok_cancel(ui, ok_lbl, can_run, tr("取消", "Cancel"));
            if ok {
                run = true;
            }
            if cancel {
                open = false;
            }
        });

    if run {
        if state.dlg.tab == 0 {
            DataDialogAction::RunSort
        } else {
            DataDialogAction::RunSplit
        }
    } else if open {
        DataDialogAction::KeepOpen
    } else {
        DataDialogAction::Close
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sheetcore::model::{Cell, Value};

    #[test]
    fn format_cf_ranges_and_sort_column_labels_respect_merges() {
        assert_eq!(format_cf_block_ranges(&[(0, 0, 9, 1), (2, 3, 4, 3)]), "A1:B10 D3:D5");

        let mut wb = Workbook::new_blank();
        wb.sheet_mut(0).set(
            0,
            0,
            Cell {
                value: Value::Text("销售额".into()),
                formula: None,
            },
        );
        wb.sheet_mut(0).merges.push((0, 0, 0, 1));
        assert_eq!(sort_column_label(&wb, 0, Some(0), 0), "A 列（销售额）");
        assert_eq!(sort_column_label(&wb, 0, Some(0), 1), "B 列（销售额）");
        assert_eq!(sort_column_label(&wb, 0, Some(0), 2), "C 列");
        assert_eq!(sort_column_label(&wb, 0, None, 0), "A 列");
    }

    #[test]
    fn sort_warn_and_data_dialog_handle_escape_and_render_cleanly() {
        let ctx = egui::Context::default();
        let mut warn = SortWarnDlg {
            owner: (1, 1),
            current_rect: (0, 0, 4, 0),
            expanded_rect: (0, 0, 4, 2),
            expand: true,
            action: SortWarnAction::Quick { col: 0, asc: true },
        };
        let esc_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1024.0, 768.0),
            )),
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut out = SortWarnDialogAction::KeepOpen;
        let _ = ctx.run(esc_input.clone(), |ctx| {
            out = show_sort_warn_dialog(ctx, &mut warn);
        });
        assert_eq!(out, SortWarnDialogAction::Close);

        let wb = Workbook::new_blank();
        let mut dlg = DataDlg {
            tab: 1,
            keys: vec![(0, true, true)],
            header: true,
            case_sensitive: false,
            sort_mode: 0,
            custom: String::new(),
            sort_by_row: false,
            sort_color_rgb: None,
            sort_icon: None,
            delim: ",".into(),
            extra_delims: String::new(),
            quote: true,
            merge_consecutive: false,
            detect_types: true,
            split_fixed: false,
            widths: String::new(),
            destination: String::new(),
            col_modes: String::new(),
        };
        let mut data_out = DataDialogAction::KeepOpen;
        let _ = ctx.run(esc_input, |ctx| {
            data_out = show_data_dialog(
                ctx,
                &mut DataDialogCtx {
                    dlg: &mut dlg,
                    wb: &wb,
                    sheet_idx: 0,
                    sel: (0, 0),
                    sel_rect: (0, 0, 3, 1),
                },
            );
        });
        assert_eq!(data_out, DataDialogAction::Close);
    }
}
