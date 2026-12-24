//! UI-22 命令搜索浮层（Ctrl+Q / Alt+Q）：纯窄上下文 `Ctx -> Vec<CommandPaletteAction>` 渲染模块。
//!
//! 本模块不持有或引用应用外壳类型，仅接收命令条目切片与搜索浮层最小状态，
//! 由调用方负责在关闭/执行后派发焦点清理与功能区命令。

use std::collections::HashMap;

use eframe::egui::{self, Color32, FontId, Key, Rect, Sense, Stroke, Vec2};

use crate::{cmdusage, debug_flags, paint_fitted_label, palette, theme, ui_icons, ui_kit};

/// 命令搜索面板的最小渲染上下文。
pub(crate) struct CommandPaletteCtx<'a> {
    pub(crate) open: &'a mut bool,
    pub(crate) query: &'a mut String,
    pub(crate) selected_idx: &'a mut usize,
    pub(crate) dialog_modal: &'a mut bool,
    pub(crate) entries: &'a [palette::Entry],
    pub(crate) shortcut_triggered: bool,
}

/// 命令搜索面板向宿主返回的动作。
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandPaletteAction {
    ClearGridFocus,
    RunRibbonAction(String),
}

/// 渲染 Ctrl+Q 命令搜索面板并返回待派发动作。
pub(crate) fn show(
    ctx: &egui::Context,
    state: &mut CommandPaletteCtx<'_>,
) -> Vec<CommandPaletteAction> {
    let usage = cmdusage::load();
    show_with_usage(ctx, state, &usage)
}

/// 带显式频率表的命令搜索面板渲染入口（便于单测与无盘隔离验证）。
pub(crate) fn show_with_usage(
    ctx: &egui::Context,
    state: &mut CommandPaletteCtx<'_>,
    usage: &HashMap<String, u32>,
) -> Vec<CommandPaletteAction> {
    let mut actions = Vec::new();
    if !*state.open {
        return actions;
    }
    let session_id = egui::Id::new("command_search_active");
    let opening =
        ctx.data_mut(|d| !std::mem::replace(d.get_temp_mut_or_default::<bool>(session_id), true));
    let reset = opening || state.shortcut_triggered;
    if reset {
        *state.selected_idx = 0;
    }
    let pal = theme::palette();
    let screen = ctx.screen_rect();
    let pw = 516.0f32.min((screen.width() - 24.0).max(1.0));
    let px = screen.center().x - pw * 0.5;
    let py = screen.top() + if screen.height() < 500.0 { 12.0 } else { 56.0 };
    *state.dialog_modal = true;
    let input_id = egui::Id::new("command_search_input");
    let search_keys = !ui_kit::any_text_edit_context_menu_open(ctx)
        && !ui_kit::text_edit_ime_busy(ctx, input_id)
        && !ui_kit::ime_event_in_frame(ctx);
    let mut dismiss = search_keys && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Escape));
    // Single-line TextEdit stops at Enter, even if the same frame contains more input.
    // Submit after the field has processed every text event from this frame.
    let submit = search_keys && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, Key::Enter));
    let mut run = None;
    let pal_card_id = egui::Id::new("cmd_palette_card");
    let pal_enter = ui_kit::anim_enter(ctx, pal_card_id);
    let pal_scrim = ui_kit::lerp_color(Color32::TRANSPARENT, pal.dialog_scrim, pal_enter);
    egui::Area::new(egui::Id::new("cmd_palette_backdrop"))
        .order(egui::Order::Middle)
        .fixed_pos(screen.min)
        .show(ctx, |ui| {
            if pal_scrim != Color32::TRANSPARENT {
                ui.painter().rect_filled(screen, 0.0, pal_scrim);
            }
            if ui
                .interact(
                    screen,
                    egui::Id::new("cmd_palette_bg_click"),
                    Sense::click(),
                )
                .clicked()
            {
                dismiss = true;
            }
        });
    let pal_default_h = (screen.height() - py - 16.0).clamp(240.0, 480.0);
    egui::Area::new(pal_card_id)
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(px, py + (1.0 - pal_enter) * 3.0))
        .default_size(Vec2::new(pw, pal_default_h))
        .show(ctx, |ui| {
            let card = egui::Frame::NONE
                .fill(pal.dialog_bg)
                .stroke(Stroke::new(1.0_f32, pal.card_border))
                .corner_radius(crate::tokens::surface::DIALOG_R)
                .shadow(ui_kit::card_shadow(pal, 20, 8))
                .inner_margin(egui::Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width((pw - 24.0).max(1.0));
                    let (field, _) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 36.0),
                        Sense::hover(),
                    );
                    ui.painter().rect(
                        field,
                        6.0,
                        pal.grid_bg,
                        Stroke::new(1.5_f32, pal.accent),
                        egui::StrokeKind::Inside,
                    );
                    ui_icons::draw_mono(
                        ui.painter(),
                        Rect::from_center_size(
                            field.left_center() + Vec2::new(17.0, 0.0),
                            Vec2::splat(16.0),
                        ),
                        ui_icons::Icon::Find,
                        pal.accent,
                    );
                    let edit_rect = Rect::from_min_max(
                        field.min + Vec2::new(32.0, 4.0),
                        field.max - Vec2::new(8.0, 4.0),
                    );
                    let mut field_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(edit_rect)
                            .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    );
                    let typing = ctx.input(|i| {
                        i.events.iter().any(|event| {
                            matches!(
                                event,
                                egui::Event::Text(_)
                                    | egui::Event::Paste(_)
                                    | egui::Event::Ime(_)
                            )
                        })
                    });
                    if reset || typing {
                        ctx.memory_mut(|m| m.request_focus(input_id));
                    }
                    let input = ui_kit::singleline_edit_with_id(&mut field_ui, input_id, state.query, |edit| {
                        edit.frame(false)
                            .font(FontId::proportional(13.0))
                            .text_color(pal.text)
                            .hint_text(
                                egui::RichText::new(crate::i18n::pick(
                                    "搜索命令名称或功能区路径",
                                    "Search commands or ribbon path",
                                ))
                                .color(pal.text_weak),
                            )
                            .desired_width(edit_rect.width())
                    });

                    // Read the query after TextEdit consumes this frame's text, including IME commits.
                    let mut hits = palette::filter(state.entries, state.query);
                    palette::rank_entries(&mut hits, state.query, usage);
                    let down = search_keys && ctx.input(|i| i.key_pressed(Key::ArrowDown));
                    let up = search_keys && ctx.input(|i| i.key_pressed(Key::ArrowUp));
                    if down || up {
                        input.request_focus();
                    }
                    *state.selected_idx = if input.changed() {
                        0
                    } else {
                        palette::step_index(
                            *state.selected_idx,
                            hits.len(),
                            down as isize - up as isize,
                        )
                    };
                    if debug_flags::is_set("SC_PALETTE_LOG") {
                        eprintln!(
                            "[palette] down={down} up={up} idx={} hits={}",
                            *state.selected_idx,
                            hits.len()
                        );
                    }
                    ui.add_space(3.0);
                    ui.horizontal(|ui| {
                        let cnt_lbl = if crate::i18n::is_en() {
                            format!("{} commands", hits.len())
                        } else {
                            format!("{} 项命令", hits.len())
                        };
                        ui.label(
                            egui::RichText::new(cnt_lbl)
                                .size(11.0)
                                .color(pal.text_weak),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                egui::RichText::new(crate::i18n::pick(
                                    "↑↓ 选择　Enter 执行　Esc 关闭",
                                    "↑↓ Select   Enter Run   Esc Close",
                                ))
                                .size(11.0)
                                .color(pal.text_weak),
                            );
                        });
                    });
                    ui.separator();
                    if hits.is_empty() {
                        ui.add_space(14.0);
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new(crate::i18n::pick(
                                    "没有找到匹配的命令",
                                    "No matching commands",
                                ))
                                .color(pal.text_weak),
                            );
                        });
                        ui.add_space(14.0);
                    } else {
                        let row_height = 30.0;
                        let row_gap = 2.0;
                        let stride = row_height + row_gap;
                        let avail_h = (screen.bottom() - ui.cursor().top() - 28.0).clamp(stride, 320.0);
                        let visible_rows = (avail_h / stride).floor().max(1.0);
                        let height = (visible_rows * stride - row_gap).max(row_height);
                        ui.scope(|ui| {
                        ui.spacing_mut().item_spacing.y = row_gap;
                        ui_kit::style_list_scrollbar(ui);
                        let mut list = egui::ScrollArea::vertical()
                            .id_salt("command_results")
                            .max_height(height)
                            .min_scrolled_height(0.0)
                            .auto_shrink([false, true]);
                        if input.changed() || reset {
                            list = list.vertical_scroll_offset(0.0);
                        }
                        list.show_rows(ui, row_height, hits.len(), |ui, rows| {
                            if down || up {
                                let stride = row_height + ui.spacing().item_spacing.y;
                                let y = ui.cursor().top()
                                    + (*state.selected_idx as f32 - rows.start as f32) * stride;
                                let target = Rect::from_min_size(
                                    egui::pos2(ui.cursor().left(), y),
                                    Vec2::new(1.0, row_height),
                                );
                                ui.scroll_to_rect_animation(
                                    target,
                                    None,
                                    egui::style::ScrollAnimation::none(),
                                );
                            }
                            let is_hc = pal.theme == theme::AppTheme::HighContrast;
                            let (selected_fill, selected_ink) =
                                ui_kit::active_dialog_tab_colors(pal);
                            let sb_pad = if hits.len() as f32 > visible_rows { 12.0 } else { 4.0 };
                            // 只要当前可见列表里存在快捷键，就统一预留固定右列宽度，避免路径列参差不齐
                            let any_shortcut = hits[rows.clone()].iter().any(|e| !e.shortcut.is_empty());
                            let shortcut_col_w = if any_shortcut { 92.0_f32 } else { 0.0_f32 };
                            for index in rows {
                                let entry = &hits[index];
                                let enabled = entry.enabled;
                                let selected = index == *state.selected_idx;
                                let path = entry.path();
                                let (rect, resp) = ui.allocate_exact_size(
                                    Vec2::new((ui.available_width() - sb_pad).max(120.0), row_height),
                                    if enabled { Sense::click() } else { Sense::hover() },
                                );
                                let row_hov = ui_kit::anim_hover(
                                    ui.ctx(),
                                    resp.id.with(("cp_hov", index)),
                                    enabled && !selected && resp.hovered(),
                                );
                                let row_bg = if selected && enabled {
                                    selected_fill
                                } else if selected {
                                    pal.hover.gamma_multiply(0.5)
                                } else {
                                    ui_kit::lerp_color(Color32::TRANSPARENT, pal.hover, row_hov)
                                };
                                if row_bg != Color32::TRANSPARENT {
                                    ui.painter().rect_filled(rect, 4.0, row_bg);
                                }
                                let disabled_fg = pal.text_muted;
                                // 左侧命令图标（与功能区保持一致）
                                let icon_cx = rect.left() + 16.0;
                                if let Some(ic) = entry.icon {
                                    ui_icons::draw_excel(
                                        ui.painter(),
                                        Rect::from_center_size(egui::pos2(icon_cx, rect.center().y), Vec2::splat(15.0)),
                                        ic,
                                        if !enabled {
                                            disabled_fg
                                        } else if selected {
                                            selected_ink
                                        } else {
                                            pal.text
                                        },
                                        enabled,
                                    );
                                } else {
                                    ui.painter().circle_filled(
                                        egui::pos2(icon_cx, rect.center().y),
                                        2.5,
                                        if !enabled {
                                            disabled_fg
                                        } else if selected {
                                            selected_ink
                                        } else {
                                            pal.text_muted
                                        },
                                    );
                                }
                                let right_edge = rect.right() - 8.0;
                                // 右侧快捷键胶囊（固定列槽，11pt 等宽键帽）
                                if !entry.shortcut.is_empty() {
                                    let sc_w = (ui
                                        .painter()
                                        .layout_no_wrap(
                                            entry.shortcut.to_owned(),
                                            FontId::monospace(11.0),
                                            Color32::PLACEHOLDER,
                                        )
                                        .size()
                                        .x
                                        + 12.0)
                                        .min(shortcut_col_w.max(48.0));
                                    let sc_r = Rect::from_min_size(
                                        egui::pos2(right_edge - sc_w, rect.center().y - 10.0),
                                        Vec2::new(sc_w, 20.0),
                                    );
                                    ui_kit::paint_keycap(
                                        ui.painter(),
                                        sc_r,
                                        &entry.shortcut,
                                        pal,
                                        selected && enabled,
                                    );
                                }
                                let path_right = if shortcut_col_w > 0.0 {
                                    right_edge - shortcut_col_w - 8.0
                                } else {
                                    right_edge
                                };
                                let path_font = FontId::proportional(11.0);
                                let path_width = ui
                                    .painter()
                                    .layout_no_wrap(
                                        path.clone(),
                                        path_font.clone(),
                                        pal.text_weak,
                                    )
                                    .size()
                                    .x
                                    .min(rect.width() * 0.34);
                                let path_rect = Rect::from_min_max(
                                    egui::pos2((path_right - path_width).max(rect.left() + 80.0), rect.top()),
                                    egui::pos2(path_right.max(rect.left() + 80.0), rect.bottom()),
                                );
                                let label_rect = Rect::from_min_max(
                                    egui::pos2(rect.left() + 30.0, rect.top()),
                                    egui::pos2((path_rect.left() - 10.0).max(rect.left() + 60.0), rect.bottom()),
                                );
                                paint_fitted_label(
                                    ui.painter(),
                                    label_rect,
                                    &entry.label,
                                    if selected && enabled {
                                        ui_kit::medium_in(ctx, 12.0)
                                    } else {
                                        FontId::proportional(12.0)
                                    },
                                    if !enabled {
                                        disabled_fg
                                    } else if selected {
                                        selected_ink
                                    } else {
                                        pal.text
                                    },
                                );
                                paint_fitted_label(
                                    ui.painter(),
                                    path_rect,
                                    &path,
                                    path_font,
                                    if !enabled {
                                        disabled_fg
                                    } else if selected && (is_hc || !pal.theme.is_dark()) {
                                        selected_ink
                                    } else {
                                        pal.text_weak
                                    },
                                );
                                ui_kit::a11y_name(&resp, &entry.label, enabled, Some(selected));
                                ui_kit::tab_focus_ring(ui, &resp, rect, f32::from(crate::tokens::surface::CONTROL_R), selected && enabled);
                                if enabled && resp.gained_focus() && !down && !up {
                                    *state.selected_idx = index;
                                }
                                let hover_tip = if !enabled {
                                    entry
                                        .disabled_tip
                                        .clone()
                                        .unwrap_or_else(|| {
                                            format!(
                                                "{} · {path}（{}）",
                                                entry.label,
                                                crate::i18n::pick("当前不可用", "Unavailable")
                                            )
                                        })
                                } else {
                                    format!("{} · {path}", entry.label)
                                };
                                if resp.on_hover_text(hover_tip).clicked() && enabled {
                                    run = Some(entry.action.clone());
                                }
                            }
                        });
                        });
                    }
                    if run.is_none() && submit {
                        if let Some(entry) = hits.get(*state.selected_idx)
                            && entry.enabled
                        {
                            run = Some(entry.action.clone());
                        }
                    }
                });
            ui_kit::paint_dark_top_specular(
                ui.painter(),
                card.response.rect,
                f32::from(crate::tokens::surface::DIALOG_R),
                pal,
                pal_enter,
            );
        });
    if dismiss || run.is_some() {
        *state.open = false;
        ctx.data_mut(|d| d.remove::<bool>(session_id));
        if ctx.memory(|m| m.has_focus(input_id)) {
            ctx.memory_mut(|m| m.surrender_focus(input_id));
        }
        ctx.memory_mut(|m| m.stop_text_input());
        if dismiss {
            actions.push(CommandPaletteAction::ClearGridFocus);
        }
    }
    if !dismiss {
        if let Some(action) = run {
            if debug_flags::is_set("SC_PALETTE_LOG") {
                eprintln!("[palette] run={action}");
            }
            actions.push(CommandPaletteAction::RunRibbonAction(action));
        }
    }
    actions
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entries() -> Vec<palette::Entry> {
        vec![
            palette::Entry {
                action: "SortAsc".into(),
                ctl_id: "SortAsc".into(),
                label: "升序排序".into(),
                group: "排序和筛选".into(),
                tab: "数据".into(),
                icon: None,
                shortcut: String::new(),
                order: 0,
                enabled: true,
                disabled_tip: None,
            },
            palette::Entry {
                action: "InsertPivot".into(),
                ctl_id: "InsertPivot".into(),
                label: "数据透视表".into(),
                group: "表格".into(),
                tab: "插入".into(),
                icon: None,
                shortcut: String::new(),
                order: 1,
                enabled: true,
                disabled_tip: None,
            },
        ]
    }

    #[test]
    fn command_palette_ime_commit_does_not_run_or_move_the_selection() {
        let _env = crate::test_env::TestEnv::new("palette-ime");
        let ctx = egui::Context::default();
        let entries = sample_entries();
        let mut open = true;
        let mut query = String::new();
        let mut selected_idx = 0;
        let mut dialog_modal = false;
        let mut state = CommandPaletteCtx {
            open: &mut open, query: &mut query, selected_idx: &mut selected_idx,
            dialog_modal: &mut dialog_modal, entries: &entries, shortcut_triggered: false,
        };
        let step = |state: &mut CommandPaletteCtx<'_>, events| {
            let mut actions = Vec::new();
            let _ = ctx.run(egui::RawInput { events, ..Default::default() }, |ctx| {
                actions.extend(show_with_usage(ctx, state, &HashMap::new()));
            });
            actions
        };
        let key = |key, pressed| egui::Event::Key {
            key, pressed, physical_key: None, repeat: false, modifiers: egui::Modifiers::NONE,
        };
        assert!(step(&mut state, vec![]).is_empty());
        assert!(step(&mut state, vec![
            egui::Event::Ime(egui::ImeEvent::Enabled),
            egui::Event::Ime(egui::ImeEvent::Preedit("tou".into())),
            key(Key::ArrowDown, true), key(Key::ArrowDown, false),
        ]).is_empty());
        assert_eq!(*state.selected_idx, 0);
        assert!(step(&mut state, vec![
            egui::Event::Ime(egui::ImeEvent::Commit("透视".into())),
            key(Key::Enter, true), key(Key::Enter, false),
        ]).is_empty());
        assert!(*state.open);
        assert_eq!(state.query, "透视");
        assert_eq!(step(&mut state, vec![key(Key::Enter, true)]),
            vec![CommandPaletteAction::RunRibbonAction("InsertPivot".into())]);
        assert!(!*state.open);
    }

    #[test]
    fn command_palette_enter_executes_selected_and_escape_dismisses() {
        let ctx = egui::Context::default();
        let entries = sample_entries();
        let mut usage = HashMap::new();
        usage.insert("SortAsc".into(), 10);

        // 1. Open and press ArrowDown + Enter -> usage ranks SortAsc first, ArrowDown selects InsertPivot.
        let mut open = true;
        let mut query = String::new();
        let mut selected_idx = 0usize;
        let mut dialog_modal = false;
        let mut raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            events: vec![
                egui::Event::Key {
                    key: Key::ArrowDown,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::Key {
                    key: Key::Enter,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
            ..Default::default()
        };
        let mut emitted = Vec::new();
        let _ = ctx.run(raw.clone(), |ctx| {
            emitted = show_with_usage(
                ctx,
                &mut CommandPaletteCtx {
                    open: &mut open,
                    query: &mut query,
                    selected_idx: &mut selected_idx,
                    dialog_modal: &mut dialog_modal,
                    entries: &entries,
                    shortcut_triggered: true,
                },
                &usage,
            );
        });
        assert!(!open);
        assert!(dialog_modal);
        assert_eq!(
            emitted,
            vec![CommandPaletteAction::RunRibbonAction("InsertPivot".into())]
        );

        // 2. Escape dismisses and clears grid focus without running any ribbon command.
        open = true;
        raw.events = vec![egui::Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }];
        let _ = ctx.run(raw, |ctx| {
            emitted = show_with_usage(
                ctx,
                &mut CommandPaletteCtx {
                    open: &mut open,
                    query: &mut query,
                    selected_idx: &mut selected_idx,
                    dialog_modal: &mut dialog_modal,
                    entries: &entries,
                    shortcut_triggered: false,
                },
                &usage,
            );
        });
        assert!(!open);
        assert_eq!(emitted, vec![CommandPaletteAction::ClearGridFocus]);
    }

    #[test]
    fn m4_command_palette_blocks_disabled_entries_and_ribbon_dispatch() {
        let _env = crate::test_env::TestEnv::new("m4-command-palette-disabled");
        let ctx = egui::Context::default();

        // 1) Pure palette UI: Enter on a disabled entry must NOT emit RunRibbonAction.
        let disabled_entries = vec![palette::Entry {
            action: "Bold".into(),
            ctl_id: "Bold".into(),
            label: "加粗".into(),
            group: "字体".into(),
            tab: "开始".into(),
            icon: None,
            shortcut: "Ctrl+B".into(),
            order: 0,
            enabled: false,
            disabled_tip: Some("工作表受保护".into()),
        }];
        let mut open = true;
        let mut query = String::new();
        let mut selected_idx = 0usize;
        let mut dialog_modal = false;
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::pos2(0.0, 0.0), Vec2::new(1024.0, 768.0))),
            events: vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        let mut emitted = Vec::new();
        let _ = ctx.run(raw, |ctx| {
            emitted = show_with_usage(
                ctx,
                &mut CommandPaletteCtx {
                    open: &mut open,
                    query: &mut query,
                    selected_idx: &mut selected_idx,
                    dialog_modal: &mut dialog_modal,
                    entries: &disabled_entries,
                    shortcut_triggered: true,
                },
                &HashMap::new(),
            );
        });
        assert!(emitted.is_empty(), "disabled command must not emit RunRibbonAction: {emitted:?}");
        assert!(open, "pressing Enter on disabled command must not silently close & run");

        // 2) SheetApp integration: palette::entries reflects ctl_state(...).enabled and
        //    run_palette_ribbon_action refuses disabled commands (both contextual & edit-blocked)!
        let mut app = crate::SheetApp::new_with_context(&ctx, None);
        app.sel = (0, 0);
        app.sel_end = (0, 0);
        app.wb.dirty = false;
        let all = palette::entries(&app);
        let merge_entry = all
            .iter()
            .find(|e| e.action == "MergeCells")
            .expect("MergeCells entry exists in ribbon palette");
        assert!(!merge_entry.enabled, "MergeCells must be disabled on a single cell");
        assert!(!app.run_palette_ribbon_action("MergeCells", &all, &ctx));
        assert!(app.wb.sheet(0).merges.is_empty());

        // Protected sheet disables MergeCenter even on a multi-cell selection.
        app.sel = (0, 0);
        app.sel_end = (0, 1);
        app.wb.sheet_mut(0).protection = Some(sheetcore::protection::SheetProtection::default());
        let blocked_entries = palette::entries(&app);
        let mc_entry = blocked_entries
            .iter()
            .find(|e| e.action == "MergeCenter")
            .expect("MergeCenter entry exists in ribbon palette");
        assert!(!mc_entry.enabled, "MergeCenter must be disabled on protected locked selection");
        assert!(!app.run_palette_ribbon_action("MergeCenter", &blocked_entries, &ctx));
        assert!(app.wb.sheet(0).merges.is_empty());
        assert!(!app.wb.dirty);

        // When unprotected, MergeCenter executes normally through run_palette_ribbon_action.
        app.wb.sheet_mut(0).protection = None;
        let enabled_entries = palette::entries(&app);
        let mc_ok = enabled_entries
            .iter()
            .find(|e| e.action == "MergeCenter")
            .expect("MergeCenter entry exists");
        assert!(mc_ok.enabled);
        assert!(app.run_palette_ribbon_action("MergeCenter", &enabled_entries, &ctx));
        assert_eq!(app.wb.sheet(0).merges.len(), 1);
    }
}
