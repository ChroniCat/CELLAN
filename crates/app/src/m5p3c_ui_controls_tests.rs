#![cfg(test)]

use super::*;
use eframe::egui::accesskit::{Role, Toggled};
use eframe::egui::{
    self, Color32, Event, Key, Modifiers, MouseWheelUnit, PointerButton, Pos2, Rect, Shape, Stroke,
    Vec2,
};
use sheetcore::cascade_dv::CascadeDataLayout;
use sheetcore::dv::{DataValidation, DvKind, DvOp, DvStyle};
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::protection::SheetProtection;
use sheetcore::search::Hit;

fn text_cell(s: &str) -> Cell {
    Cell {
        value: Value::Text(s.into()),
        formula: None,
    }
}

fn base_app(ctx: &egui::Context) -> Box<SheetApp> {
    let mut app = SheetApp::new_with_context(ctx, None);
    app.workspace.show_start = false;
    app.workspace.has_open_workbook = true;
    app
}

fn raw_input(events: Vec<Event>, time: f64, width: f32, height: f32) -> egui::RawInput {
    egui::RawInput {
        events,
        time: Some(time),
        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(width, height))),
        ..Default::default()
    }
}

fn key_press(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn pointer_button(pos: Pos2, pressed: bool) -> Vec<Event> {
    vec![
        Event::PointerMoved(pos),
        Event::PointerButton {
            pos,
            pressed,
            button: PointerButton::Primary,
            modifiers: Modifiers::NONE,
        },
    ]
}

fn collect_texts_from_shape(shape: &Shape, out: &mut Vec<(String, Rect)>) {
    match shape {
        Shape::Text(t) => {
            out.push((
                t.galley.text().to_owned(),
                t.galley.rect.translate(t.pos.to_vec2()),
            ));
        }
        Shape::Vec(items) => {
            for item in items {
                collect_texts_from_shape(item, out);
            }
        }
        _ => {}
    }
}

fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, Rect)> {
    let mut out = Vec::new();
    for clipped in shapes {
        collect_texts_from_shape(&clipped.shape, &mut out);
    }
    out
}

fn collect_rects_from_shape(shape: &Shape, out: &mut Vec<(Rect, Color32, Stroke)>) {
    match shape {
        Shape::Rect(r) => {
            out.push((r.rect, r.fill, r.stroke));
        }
        Shape::Vec(items) => {
            for item in items {
                collect_rects_from_shape(item, out);
            }
        }
        _ => {}
    }
}

fn collect_rects(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Rect, Color32, Stroke)> {
    let mut out = Vec::new();
    for clipped in shapes {
        collect_rects_from_shape(&clipped.shape, &mut out);
    }
    out
}

fn find_exact_text(shapes: &[egui::epaint::ClippedShape], needle: &str) -> Option<Rect> {
    collect_texts(shapes)
        .into_iter()
        .find_map(|(txt, rect)| (txt == needle).then_some(rect))
}

fn run_full_app_frame(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<Event>,
    time: f64,
) -> egui::FullOutput {
    ctx.run(raw_input(events, time, 1220.0_f32, 820.0_f32), |ctx| {
        crate::ui_kit::reset_dialog_blocking(ctx);
        let mut frame = eframe::Frame::_new_kittest();
        eframe::App::update(app, ctx, &mut frame);
    })
}

fn run_ribbon_frame(
    app: &mut SheetApp,
    ctx: &egui::Context,
    events: Vec<Event>,
    time: f64,
) -> egui::FullOutput {
    ctx.run(raw_input(events, time, 1760.0_f32, 660.0_f32), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.spacing_mut().item_spacing = Vec2::ZERO;
            ui.horizontal(|ui| crate::ribbon::ui::tabs(app, ui));
            ui.horizontal_top(|ui| crate::ribbon::ui::body(app, ui));
        });
    })
}

// ============================================================================
// #511 — Find results list skips locked/unselectable cells across full circle
// ============================================================================

#[test]
fn m5p3c_511_find_result_list_skips_locked_unselectable_cells() {
    let _env = crate::test_env::TestEnv::new("m5p3c-511-find-locked");
    let ctx = egui::Context::default();
    let mut app = base_app(&ctx);

    let mut unlocked_style = app.wb.styles.get(0).clone();
    unlocked_style.locked = false;
    let unlocked = app.wb.styles.intern(unlocked_style);

    for r in 0..3u32 {
        app.wb.sheet_mut(0).set(r, 0, text_cell("match"));
        if r != 1 {
            app.wb.sheet_mut(0).set_style(r, 0, unlocked);
        }
    }
    let mut prot = SheetProtection {
        sheet: true,
        ..Default::default()
    };
    prot.perms.select_unlocked = true;
    prot.perms.select_locked = false;
    app.wb.sheet_mut(0).protection = Some(prot);

    app.find.scope = 0;
    app.find.find = "match".into();
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.refresh_inline_find_hits();
    let hits = app.current_find_hits().expect("hits ready");
    assert_eq!(hits.len(), 3);

    // Forward from A1 must skip locked A2 and land on A3, then wrap to A1.
    app.step_find_result_list(&hits, false);
    assert_eq!(
        app.sel,
        (2, 0),
        "forward step from A1 must skip locked A2 and land on A3"
    );
    assert_eq!(
        app.find.scroll_to_hit,
        Some(Hit {
            sheet: 0,
            row: 2,
            col: 0
        })
    );

    app.step_find_result_list(&hits, false);
    assert_eq!(app.sel, (0, 0), "forward step from A3 must wrap to A1");
    assert_eq!(
        app.find.scroll_to_hit,
        Some(Hit {
            sheet: 0,
            row: 0,
            col: 0
        })
    );

    // Backward from A3 must skip locked A2 and land on A1, then wrap to A3.
    app.sel = (2, 0);
    app.sel_end = (2, 0);
    app.step_find_result_list(&hits, true);
    assert_eq!(
        app.sel,
        (0, 0),
        "backward step from A3 must skip locked A2 and land on A1"
    );
    assert_eq!(
        app.find.scroll_to_hit,
        Some(Hit {
            sheet: 0,
            row: 0,
            col: 0
        })
    );

    app.step_find_result_list(&hits, true);
    assert_eq!(app.sel, (2, 0), "backward step from A1 must wrap to A3");
    assert_eq!(
        app.find.scroll_to_hit,
        Some(Hit {
            sheet: 0,
            row: 2,
            col: 0
        })
    );

    // When EVERY hit is locked, stepping must keep selection unchanged and must NOT point
    // scroll_to_hit at an unselectable cell.
    for r in [0u32, 2u32] {
        app.wb.sheet_mut(0).set_style(r, 0, 0);
    }
    app.wb.sheet_mut(0).set_style(0, 1, unlocked);
    app.sel = (0, 1);
    app.sel_end = (0, 1);
    app.find.scroll_to_hit = None;
    for backwards in [false, true] {
        app.step_find_result_list(&hits, backwards);
        assert_eq!(
            app.sel,
            (0, 1),
            "all-locked hits must not move selection (backwards={backwards})"
        );
        assert_eq!(
            app.find.scroll_to_hit, None,
            "failed step must not update scroll_to_hit to a locked cell"
        );
    }

    // Unprotected control: all 3 hits (including A2) are reachable in order.
    app.wb.sheet_mut(0).protection = None;
    app.sel = (0, 0);
    app.sel_end = (0, 0);
    app.step_find_result_list(&hits, false);
    assert_eq!(app.sel, (1, 0));
    app.step_find_result_list(&hits, false);
    assert_eq!(app.sel, (2, 0));
}

// ============================================================================
// #561 — Cascade DV wizard detail column picker reaches beyond 64 columns
// ============================================================================

#[test]
fn m5p3c_561_cascade_wizard_column_picker_reaches_beyond_64_columns() {
    let env = crate::test_env::TestEnv::new("m5p3c-561-cascade-col-picker");
    let _zh = env.chinese_controls();
    let ctx = egui::Context::default();

    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    // Wide detail table A1:EA4 (131 cols): col 0 (A), col 63 (BL), col 64 (BM), col 130 (EA).
    sh.set(0, 0, text_cell("大区"));
    sh.set(0, 63, text_cell("第64列"));
    sh.set(0, 64, text_cell("城市"));
    sh.set(0, 130, text_cell("最右区县"));

    let rows = [
        (1u32, "华南", "M1", "广州", "天河"),
        (2u32, "华南", "M2", "深圳", "南山"),
        (3u32, "华东", "M3", "上海", "浦东"),
    ];
    for (r, l1, mid, l2, l3) in rows {
        sh.set(r, 0, text_cell(l1));
        sh.set(r, 63, text_cell(mid));
        sh.set(r, 64, text_cell(l2));
        sh.set(r, 130, text_cell(l3));
    }

    let mut state = crate::cascade_dv_ui::open_state(&wb, 1, 0, (0, 0, 3, 130));
    state.layout = CascadeDataLayout::DetailColumns;
    state.source_range_text = "A1:EA4".into();
    state.has_header = true;
    state.level_count = 3;
    state.col_l1_offset = 0;
    state.col_l2_offset = 1;
    state.col_l3_offset = 2;
    state.preview_dirty = true;

    let mut now = 0.0_f64;
    let mut step = |events: Vec<Event>, st: &mut crate::cascade_dv_ui::CascadeWizardState| {
        now += 0.05_f64;
        ctx.run(raw_input(events, now, 1280.0_f32, 920.0_f32), |ctx| {
            crate::ui_kit::reset_dialog_blocking(ctx);
            let _ = crate::cascade_dv_ui::show_wizard_window(ctx, st, &wb, false);
        })
    };

    // Two+ frames so the egui::Window finishes sizing and paints.
    let _ = step(vec![], &mut state);
    let _ = step(vec![], &mut state);

    let mut pick_from_wide_dropdown =
        |trigger_label: &str, must_see_labels: &[&str], click_label: &str, st: &mut crate::cascade_dv_ui::CascadeWizardState| {
            let cur_frame = step(vec![], st);
            let trigger_rect = find_exact_text(&cur_frame.shapes, trigger_label)
                .unwrap_or_else(|| panic!("missing column picker trigger `{trigger_label}`"));
            let click_pos = trigger_rect.center();
            let _ = step(vec![Event::PointerMoved(click_pos)], st);
            let _ = step(pointer_button(click_pos, true), st);
            let _ = step(pointer_button(click_pos, false), st);
            let open_out = step(vec![], st);

            // Column D ("第 4 列 (D)") only appears inside the opened dropdown list, giving a
            // guaranteed scroll anchor inside the popup's ScrollArea.
            let anchor_rect = find_exact_text(&open_out.shapes, "第 4 列 (D)")
                .expect("column dropdown popup should open and paint column D");
            let scroll_pt = anchor_rect.center();

            let mut seen = vec![false; must_see_labels.len()];
            let mut target_rect = None;
            let mut cur_out = open_out;
            for _ in 0..80 {
                let painted = collect_texts(&cur_out.shapes);
                for (idx, want) in must_see_labels.iter().enumerate() {
                    if painted.iter().any(|(txt, _)| txt == want) {
                        seen[idx] = true;
                    }
                }
                if let Some((_, rect)) = painted.iter().find(|(txt, _)| txt == click_label) {
                    if seen.iter().all(|&ok| ok) {
                        // Let smooth scroll settle completely before sampling click coordinates.
                        let mut settled = cur_out;
                        for _ in 0..6 {
                            settled = step(vec![Event::PointerMoved(scroll_pt)], st);
                        }
                        if let Some(final_rect) = find_exact_text(&settled.shapes, click_label) {
                            target_rect = Some(final_rect);
                        } else {
                            target_rect = Some(*rect);
                        }
                        break;
                    }
                }
                let _ = step(
                    vec![
                        Event::PointerMoved(scroll_pt),
                        Event::MouseWheel {
                            unit: MouseWheelUnit::Point,
                            delta: Vec2::new(0.0_f32, -120.0_f32),
                            modifiers: Modifiers::NONE,
                        },
                    ],
                    st,
                );
                cur_out = step(vec![Event::PointerMoved(scroll_pt)], st);
            }

            for (idx, want) in must_see_labels.iter().enumerate() {
                assert!(
                    seen[idx],
                    "column option `{want}` must be reachable in wide column picker"
                );
            }
            let pick_rect = target_rect
                .unwrap_or_else(|| panic!("target column `{click_label}` was never painted"));
            let p = pick_rect.center();
            let _ = step(vec![Event::PointerMoved(p)], st);
            let _ = step(pointer_button(p, true), st);
            let _ = step(pointer_button(p, false), st);
            let _ = step(vec![], st);
        };

    // L2 picker must reach both col 64 (BL) and col 65 (BM), and select BM (offset 64).
    pick_from_wide_dropdown("第 2 列 (B)", &["BL (第64列)", "BM (城市)"], "BM (城市)", &mut state);
    assert_eq!(
        state.col_l2_offset, 64,
        "L2 picker must allow selecting column 65 (BM)"
    );

    // L3 picker must reach rightmost column 131 (EA, offset 130).
    pick_from_wide_dropdown("第 3 列 (C)", &["EA (最右区县)"], "EA (最右区县)", &mut state);
    assert_eq!(
        state.col_l3_offset, 130,
        "L3 picker must allow selecting rightmost column EA"
    );

    let tree = state
        .preview_tree
        .as_ref()
        .expect("preview tree should build from A + BM + EA");
    assert_eq!(tree.levels, 3);
    assert_eq!(tree.level1_count(), 2);
    assert_eq!(tree.level2_count(), 3);
    assert_eq!(tree.level3_count(), 3);
    assert_eq!(tree.level3_for(0, 0), &["天河".to_owned()]);
}

#[test]
fn m5p3c_561_cascade_wizard_column_picker_filters_by_column_letter_to_xfd() {
    let env = crate::test_env::TestEnv::new("m5p3c-561-cascade-col-xfd");
    let _zh = env.chinese_controls();
    let ctx = egui::Context::default();

    let mut wb = Workbook::new_blank();
    let sh = wb.sheet_mut(0);
    let last_col = sheetcore::sync::MAX_COLS - 1; // XFD (16383)
    sh.set(0, 0, text_cell("一级"));
    sh.set(0, 64, text_cell("二级"));
    sh.set(0, last_col, text_cell("末列"));
    sh.set(1, 0, text_cell("华北"));
    sh.set(1, 64, text_cell("北京"));
    sh.set(1, last_col, text_cell("海淀"));

    let mut state = crate::cascade_dv_ui::open_state(&wb, 1, 0, (0, 0, 1, last_col));
    state.layout = CascadeDataLayout::DetailColumns;
    state.source_range_text = "A1:XFD2".into();
    state.has_header = true;
    state.level_count = 3;
    state.col_l1_offset = 0;
    state.col_l2_offset = 64;
    state.col_l3_offset = 2;
    state.preview_dirty = true;

    let mut now = 0.0_f64;
    let mut step = |events: Vec<Event>, st: &mut crate::cascade_dv_ui::CascadeWizardState| {
        now += 0.05_f64;
        ctx.run(raw_input(events, now, 1280.0_f32, 920.0_f32), |ctx| {
            crate::ui_kit::reset_dialog_blocking(ctx);
            let _ = crate::cascade_dv_ui::show_wizard_window(ctx, st, &wb, false);
        })
    };

    let _ = step(vec![], &mut state);
    let frame = step(vec![], &mut state);
    let trigger = find_exact_text(&frame.shapes, "第 3 列 (C)")
        .expect("L3 column picker trigger should be visible");
    let pos = trigger.center();
    let _ = step(vec![Event::PointerMoved(pos)], &mut state);
    let _ = step(pointer_button(pos, true), &mut state);
    let _ = step(pointer_button(pos, false), &mut state);
    let open_out = step(vec![], &mut state);

    let search_rect = find_exact_text(&open_out.shapes, "筛选列标(如 BM)或标题…")
        .expect("column picker search input should be visible");
    let sp = search_rect.center();
    let _ = step(vec![Event::PointerMoved(sp)], &mut state);
    let _ = step(pointer_button(sp, true), &mut state);
    let _ = step(pointer_button(sp, false), &mut state);
    let _ = step(vec![Event::Text("XFD".into())], &mut state);
    let filtered = step(vec![], &mut state);
    assert!(
        find_exact_text(&filtered.shapes, "XFD (末列)").is_some(),
        "typing XFD must filter directly to rightmost column XFD (末列)"
    );
    let _ = step(vec![key_press(Key::Enter)], &mut state);
    let _ = step(vec![], &mut state);

    assert_eq!(state.col_l3_offset, last_col as usize);
    let tree = state
        .preview_tree
        .as_ref()
        .expect("preview tree should build from A + BM + XFD");
    assert_eq!(tree.level3_for(0, 0), &["海淀".to_owned()]);
}

// ============================================================================
// #568 — 41st quick comment phrase rejected, draft preserved, limit shown
// ============================================================================

#[test]
fn m5p3c_568_comment_quick_phrases_rejects_41st_and_preserves_draft() {
    let env = crate::test_env::TestEnv::new("m5p3c-568-comment-phrases");
    let _zh = env.chinese_controls();

    let mut panel = crate::comments_panel::CommentsPanelState::default();
    for i in 1..=40 {
        assert!(
            panel.add_custom_phrase(&format!("custom-{i}")),
            "phrase {i} within 40-item cap must succeed"
        );
    }
    assert_eq!(panel.custom_phrases.len(), 40);
    assert!(
        !panel.add_custom_phrase("custom-1"),
        "duplicate custom phrase must return false"
    );
    assert!(
        !panel.add_custom_phrase("custom-41"),
        "41st distinct custom phrase must return false instead of silently dropping"
    );
    assert_eq!(panel.custom_phrases.len(), 40);
    assert_eq!(panel.custom_phrases.last().map(String::as_str), Some("custom-40"));

    let mut reloaded = crate::comments_panel::CommentsPanelState::default();
    reloaded.ensure_phrases_loaded();
    assert_eq!(reloaded.custom_phrases.len(), 40);
    assert_eq!(
        reloaded.custom_phrases.last().map(String::as_str),
        Some("custom-40")
    );

    // Exercise the actual Note Editor dialog "添加" button at full capacity.
    let ctx = egui::Context::default();
    panel.phrases_manage_open = true;
    panel.new_phrase_buf = "custom-41".into();
    let mut note_text = "批注正文".to_owned();
    let mut note_focus = false;
    let mut editor_ui = crate::comments_panel::NoteEditorUiState::default();
    let mut reply_buf = String::new();
    let mut show_all = false;
    let mut auto_show = false;

    let mut now = 0.0_f64;
    let mut run_note = |events: Vec<Event>, st: &mut crate::comments_panel::CommentsPanelState| {
        now += 0.05_f64;
        ctx.run(raw_input(events, now, 1280.0_f32, 1400.0_f32), |ctx| {
            crate::ui_kit::reset_dialog_blocking(ctx);
            let mut ui_ctx = crate::note_editor_dialog::NoteDialogUiCtx {
                target: crate::note_editor_dialog::NoteDialogTarget {
                    sheet_idx: 0,
                    row: 0,
                    col: 0,
                },
                text: &mut note_text,
                thread_snap: None,
                existing_author: "Alice",
                has_existing: true,
                source_missing: false,
                has_nav: false,
                default_author_for_stamp: "Alice",
                note_focus_requested: &mut note_focus,
                note_edit_anchor: Some(Pos2::new(120.0_f32, 120.0_f32)),
                note_editor_ui: &mut editor_ui,
                note_reply_buf: &mut reply_buf,
                comments_panel: st,
                show_all_comments: &mut show_all,
                auto_show_selected_comment: &mut auto_show,
            };
            let _ = crate::note_editor_dialog::show_note_dialog(ctx, &mut ui_ctx);
        })
    };

    let _ = run_note(vec![], &mut panel);
    let out = run_note(vec![], &mut panel);
    let add_rect = find_exact_text(&out.shapes, "添加")
        .expect("Add quick phrase button must be visible in note editor dialog");
    let pos = add_rect.center();
    let _ = run_note(vec![Event::PointerMoved(pos)], &mut panel);
    let _ = run_note(pointer_button(pos, true), &mut panel);
    let _ = run_note(pointer_button(pos, false), &mut panel);
    let after_out = run_note(vec![], &mut panel);

    assert_eq!(
        panel.new_phrase_buf, "custom-41",
        "unsaved draft in new_phrase_buf must be preserved when quick phrase cap is reached"
    );
    assert_eq!(panel.custom_phrases.len(), 40);
    let painted = collect_texts(&after_out.shapes);
    assert!(
        painted
            .iter()
            .any(|(txt, _)| txt.contains("40") && txt.contains("上限")),
        "dialog must display clear 40-item cap limit notice; painted={:?}",
        painted.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>()
    );
}

// ============================================================================
// #1027 — Stacked left sidebar renders resize grip, hover & margin on inner left edge
// ============================================================================

#[test]
fn m5p3c_1027_stacked_left_sidebar_places_resize_grip_on_inner_left_edge() {
    let _env = crate::test_env::TestEnv::new("m5p3c-1027-sidebar-grip");

    for (panel_id, slot, default_w, range) in [
        ("files", crate::app_state::RightSidebarSlot::Files, 252.0_f32, 200.0_f32..=420.0_f32),
        (
            "document_recovery",
            crate::app_state::RightSidebarSlot::Recovery,
            356.0_f32,
            290.0_f32..=520.0_f32,
        ),
    ] {
        let ctx = egui::Context::default();
        let mut now = 0.0_f64;

        let mut render_sidebar = |screen_w: f32, ai_open: bool, hover: Option<Pos2>| {
            let mut panel_rect = Rect::NOTHING;
            let mut last_out = egui::FullOutput::default();
            for _ in 0..25 {
                now += 0.05_f64;
                let events = hover.map(|p| vec![Event::PointerMoved(p)]).unwrap_or_default();
                last_out = ctx.run(raw_input(events, now, screen_w, 660.0_f32), |ctx| {
                    let _ = crate::ui_kit::workspace_panels::begin(
                        ctx,
                        1,
                        ai_open,
                        Some(slot),
                        false,
                    );
                    let resp = crate::ui_kit::left_side_panel_card(
                        panel_id,
                        default_w,
                        range.clone(),
                    )
                    .show(ctx, |ui, _| {
                        ui.label("侧栏正文");
                    });
                    panel_rect = resp.response.rect;
                    crate::ui_kit::workspace_panels::end(ctx);
                });
            }
            let rects = collect_rects(&last_out.shapes);
            let grip = rects
                .iter()
                .find_map(|&(r, fill, _)| {
                    (fill != Color32::TRANSPARENT
                        && r.width() >= 1.9_f32
                        && r.width() <= 3.2_f32
                        && r.height() >= 23.0_f32
                        && r.height() <= 39.0_f32)
                        .then_some(r)
                })
                .unwrap_or_else(|| panic!("{panel_id}: missing resize grip rect"));
            let card = rects
                .iter()
                .find_map(|&(r, fill, _)| {
                    (fill != Color32::TRANSPARENT
                        && r.height() > 500.0_f32
                        && r.width() >= 180.0_f32
                        && r.width() < panel_rect.width() - 8.0_f32)
                        .then_some(r)
                })
                .unwrap_or_else(|| panic!("{panel_id}: missing inner card rect"));
            (panel_rect, card, grip)
        };

        // 1. Narrow without AI -> stays left-docked, grip on inner right edge.
        let (panel_left, card_left, grip_left) = render_sidebar(960.0_f32, false, None);
        assert!(panel_left.left() <= 1.0_f32);
        assert!(
            (grip_left.center().x - panel_left.right()).abs() <= 6.0_f32,
            "{panel_id} left-docked grip must be near inner right edge: panel={panel_left:?} grip={grip_left:?}"
        );
        assert!(
            ((card_left.left() - panel_left.left()) - 8.0_f32).abs() <= 1.0_f32
                && ((panel_left.right() - card_left.right()) - 6.0_f32).abs() <= 1.0_f32,
            "{panel_id} left-docked margins should be (left=8, right=6): panel={panel_left:?} card={card_left:?}"
        );

        // 2. Narrow WITH AI -> stacked on RIGHT side, grip + hover + inner margin must move to inner LEFT edge.
        let (panel_stacked, card_stacked, grip_stacked) = render_sidebar(960.0_f32, true, None);
        assert!(
            panel_stacked.left() > 400.0_f32,
            "{panel_id} stacked panel should dock on right: {panel_stacked:?}"
        );
        assert!(
            (grip_stacked.center().x - panel_stacked.left()).abs() <= 6.0_f32,
            "{panel_id} right-stacked grip must be on inner LEFT edge, not outer right edge: panel={panel_stacked:?} grip={grip_stacked:?}"
        );
        assert!(
            ((card_stacked.left() - panel_stacked.left()) - 6.0_f32).abs() <= 1.0_f32
                && ((panel_stacked.right() - card_stacked.right()) - 8.0_f32).abs() <= 1.0_f32,
            "{panel_id} right-stacked margins should be (left=6, right=8): panel={panel_stacked:?} card={card_stacked:?}"
        );

        // Hovering the inner left seam must activate/expand the resize grip.
        let inner_left_seam = Pos2::new(panel_stacked.left() + 3.0_f32, panel_stacked.center().y);
        let (_, _, grip_hot) = render_sidebar(960.0_f32, true, Some(inner_left_seam));
        assert!(
            grip_hot.height() > 30.0_f32 && grip_hot.width() > 2.5_f32,
            "{panel_id} hovering inner left seam must expand grip: {grip_hot:?}"
        );

        // 3. Widening window unstacks back to left side -> grip returns to inner right edge.
        let (panel_wide, _, grip_wide) = render_sidebar(1600.0_f32, true, None);
        assert!(panel_wide.left() <= 1.0_f32);
        assert!(
            (grip_wide.center().x - panel_wide.right()).abs() <= 6.0_f32,
            "{panel_id} unstacked wide panel grip must return to inner right edge: panel={panel_wide:?} grip={grip_wide:?}"
        );
    }
}

// ============================================================================
// #1033 — Full-ribbon large toggle button paints persistent checked background
// ============================================================================

#[test]
fn m5p3c_1033_full_ribbon_large_toggle_paints_checked_background() {
    let env = crate::test_env::TestEnv::new("m5p3c-1033-large-toggle");
    let _zh = env.chinese_controls();
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    let mut app = base_app(&ctx);
    app.chrome.ribbon_tab = 6; // Review tab (contains ShowAllComments large toggle)
    app.app.prefs.compact_ribbon = false;

    let mut now = 0.0_f64;
    let away = Pos2::new(4.0_f32, 4.0_f32);
    let mut inspect = |a: &mut SheetApp| -> (Option<Toggled>, Vec<Color32>) {
        let mut out = egui::FullOutput::default();
        for _ in 0..20 {
            now += 0.05_f64;
            out = run_ribbon_frame(a, &ctx, vec![Event::PointerMoved(away)], now);
        }
        let tree = out
            .platform_output
            .accesskit_update
            .as_ref()
            .expect("accesskit update");
        let node = tree
            .nodes
            .iter()
            .map(|(_, n)| n)
            .find(|n| n.label().is_some_and(|s| s.contains("显示所有批注")))
            .expect("ShowAllComments button node");
        let b = node.bounds().expect("ShowAllComments bounds");
        let btn_rect = Rect::from_min_max(
            Pos2::new(b.x0 as f32, b.y0 as f32),
            Pos2::new(b.x1 as f32, b.y1 as f32),
        );
        let fills = collect_rects(&out.shapes)
            .into_iter()
            .filter_map(|(r, fill, _)| {
                (fill != Color32::TRANSPARENT
                    && (r.min - btn_rect.min).length() < 1.0_f32
                    && (r.max - btn_rect.max).length() < 1.0_f32)
                    .then_some(fill)
            })
            .collect::<Vec<_>>();
        (node.toggled(), fills)
    };

    // Unchecked baseline: no persistent fill.
    let (toggled_off, fills_off) = inspect(&mut app);
    assert!(!app.ctl_state("ShowAllComments").checked);
    assert_eq!(toggled_off, Some(Toggled::False));
    assert!(fills_off.is_empty(), "unchecked toggle should have no fill: {fills_off:?}");

    // Toggle ON and keep pointer away: checked background must stay painted.
    app.ribbon_action("ShowAllComments", &ctx);
    let (toggled_on, fills_on) = inspect(&mut app);
    assert!(app.ctl_state("ShowAllComments").checked);
    assert_eq!(toggled_on, Some(Toggled::True));
    assert!(
        !fills_on.is_empty(),
        "active large toggle button must paint a checked background even after pointer moves away"
    );

    // Toggle back OFF: checked background must clear.
    app.ribbon_action("ShowAllComments", &ctx);
    let (toggled_off2, fills_off2) = inspect(&mut app);
    assert!(!app.ctl_state("ShowAllComments").checked);
    assert_eq!(toggled_off2, Some(Toggled::False));
    assert!(fills_off2.is_empty(), "re-unchecked toggle should clear fill: {fills_off2:?}");
}

// ============================================================================
// #1043 — Right-click mini toolbar icons expose AccessKit names, toggles & focus rings
// ============================================================================

#[test]
fn m5p3c_1043_mini_toolbar_icons_expose_a11y_names_toggles_and_focus_rings() {
    let env = crate::test_env::TestEnv::new("m5p3c-1043-mini-toolbar");
    let _zh = env.chinese_controls();
    let ctx = egui::Context::default();
    ctx.enable_accesskit();

    let mut app = base_app(&ctx);
    let mut st = app.wb.styles.get(0).clone();
    st.bold = true;
    st.halign = 2; // Center
    st.format = "0%".into();
    let sid = app.wb.styles.intern(st);
    app.wb.sheet_mut(0).set_style(0, 0, sid);

    let panel = Rect::from_min_size(Pos2::new(60.0_f32, 200.0_f32), Vec2::new(230.0_f32, 300.0_f32));
    let mut now = 0.0_f64;
    let mut run_mini = |a: &mut SheetApp, events: Vec<Event>| {
        now += 0.05_f64;
        a.interaction.ctx_rects.clear();
        ctx.run(raw_input(events, now, 1120.0_f32, 660.0_f32), |ctx| {
            a.draw_mini_toolbar(ctx, panel);
        })
    };

    let mut out = egui::FullOutput::default();
    for _ in 0..4 {
        out = run_mini(&mut app, vec![]);
    }
    let tree = out
        .platform_output
        .accesskit_update
        .as_ref()
        .expect("mini toolbar accesskit update");

    let expected_labels = [
        "字体",
        "字号",
        "增大字号",
        "减小字号",
        "加粗",
        "倾斜",
        "下划线",
        "填充颜色",
        "选择填充颜色",
        "字体颜色",
        "选择字体颜色",
        "应用边框",
        "左对齐",
        "居中",
        "右对齐",
        "合并居中",
        "百分比",
        "千分位",
    ];
    for label in expected_labels {
        let found = tree
            .nodes
            .iter()
            .any(|(_, n)| n.role() == Role::Button && n.label() == Some(label));
        assert!(
            found,
            "mini toolbar missing AccessKit button label `{label}`; present={:?}",
            tree.nodes
                .iter()
                .filter_map(|(_, n)| n.label())
                .collect::<Vec<_>>()
        );
    }

    let toggled_of = |label: &str| {
        tree.nodes
            .iter()
            .find_map(|(_, n)| (n.role() == Role::Button && n.label() == Some(label)).then(|| n.toggled()))
            .flatten()
    };
    assert_eq!(toggled_of("加粗"), Some(Toggled::True));
    assert_eq!(toggled_of("倾斜"), Some(Toggled::False));
    assert_eq!(toggled_of("下划线"), Some(Toggled::False));
    assert_eq!(toggled_of("左对齐"), Some(Toggled::False));
    assert_eq!(toggled_of("居中"), Some(Toggled::True));
    assert_eq!(toggled_of("右对齐"), Some(Toggled::False));
    assert_eq!(toggled_of("合并居中"), Some(Toggled::False));
    assert_eq!(toggled_of("百分比"), Some(Toggled::True));
    assert_eq!(toggled_of("千分位"), Some(Toggled::False));
    for push_btn in ["增大字号", "减小字号", "填充颜色", "字体颜色", "应用边框"] {
        assert_eq!(
            toggled_of(push_btn),
            None,
            "non-toggle button `{push_btn}` should not report toggled state"
        );
    }

    // Tab traversal must reach small icon buttons and draw an accent focus ring.
    let accent = crate::theme::palette().accent;
    let mut grow_focus_ring = false;
    let mut center_focused = false;
    for _ in 0..24 {
        let tab_out = run_mini(&mut app, vec![key_press(Key::Tab)]);
        let Some(upd) = tab_out.platform_output.accesskit_update.as_ref() else {
            continue;
        };
        let focused = upd
            .nodes
            .iter()
            .find_map(|(id, n)| (*id == upd.focus).then_some(n));
        if let Some(node) = focused {
            if node.label() == Some("增大字号") {
                let b = node.bounds().expect("GrowFont bounds");
                let rect = Rect::from_min_max(
                    Pos2::new(b.x0 as f32, b.y0 as f32),
                    Pos2::new(b.x1 as f32, b.y1 as f32),
                );
                let paint_out = run_mini(&mut app, vec![]);
                grow_focus_ring = collect_rects(&paint_out.shapes).into_iter().any(|(r, _, st)| {
                    st.color == accent
                        && (st.width - crate::tokens::stroke::FOCUS).abs() < 0.25_f32
                        && rect.expand(1.5_f32).contains_rect(r)
                });
            } else if node.label() == Some("居中") {
                center_focused = true;
            }
        }
    }
    assert!(
        grow_focus_ring,
        "focused mini toolbar icon button `增大字号` must render a keyboard focus ring"
    );
    assert!(
        center_focused,
        "Tab navigation must reach mini toolbar alignment toggle `居中`"
    );
}

// ============================================================================
// #1080 — Undo/Redo dropdown hover highlights rows 0..=hovered and clears on unhover
// ============================================================================

#[test]
fn m5p3c_1080_undo_and_redo_dropdown_hover_highlights_prefix_and_clears() {
    let env = crate::test_env::TestEnv::new("m5p3c-1080-undo-hover");
    let _zh = env.chinese_controls();
    let ctx = egui::Context::default();
    let mut app = base_app(&ctx);

    for v in ["1", "2", "3"] {
        app.begin_edit(Some(v.into()));
        assert!(app.commit_edit(None));
    }
    assert_eq!(app.undo.depth(), (3, 0));

    let accent_tint = crate::theme::palette().accent_tint;
    let away = Pos2::new(4.0_f32, 4.0_f32);
    let mut now = 0.0_f64;

    let mut verify_dropdown = |is_undo: bool, undo_stack: &sheetcore::undo::UndoStack| {
        let mut popup = Some((is_undo, Pos2::new(100.0_f32, 100.0_f32)));
        let expected_summary = if is_undo { "撤销 3 项操作" } else { "重做 3 项操作" };
        let labels = if is_undo {
            undo_stack.undo_labels(3)
        } else {
            undo_stack.redo_labels(3)
        };
        assert_eq!(labels.len(), 3);

        let mut render = |pos: Pos2| {
            now += 0.05_f64;
            ctx.run(
                raw_input(vec![Event::PointerMoved(pos)], now, 1100.0_f32, 660.0_f32),
                |ctx| {
                    let _ = crate::small_dialogs::workspace_info::draw_undo_history_popup(
                        ctx, &mut popup, undo_stack,
                    );
                },
            )
        };

        let mut init_out = egui::FullOutput::default();
        for _ in 0..3 {
            init_out = render(away);
        }
        let mut row_rects: Vec<Rect> = collect_texts(&init_out.shapes)
            .into_iter()
            .filter_map(|(txt, r)| labels.iter().any(|l| l == &txt).then_some(r))
            .collect();
        row_rects.sort_by(|a, b| a.min.y.total_cmp(&b.min.y));
        assert_eq!(row_rects.len(), 3, "expected 3 history rows painted");

        let count_highlighted = |out: &egui::FullOutput| -> usize {
            let rects = collect_rects(&out.shapes);
            row_rects
                .iter()
                .filter(|row| {
                    rects
                        .iter()
                        .any(|&(r, fill, _)| fill == accent_tint && r.contains(row.center()))
                })
                .count()
        };

        assert_eq!(
            count_highlighted(&init_out),
            0,
            "unhovered dropdown must highlight 0 rows (is_undo={is_undo})"
        );

        // Hover the 3rd item (index 2): rows 0, 1, 2 must all highlight.
        let mut hov_out = egui::FullOutput::default();
        for _ in 0..3 {
            hov_out = render(row_rects[2].center());
        }
        assert!(
            find_exact_text(&hov_out.shapes, expected_summary).is_some(),
            "hovering 3rd item should show `{expected_summary}`"
        );
        assert_eq!(
            count_highlighted(&hov_out),
            3,
            "hovering 3rd item must highlight all rows 0..=2 (is_undo={is_undo})"
        );

        // Move pointer away: highlight must clear.
        let mut clear_out = egui::FullOutput::default();
        for _ in 0..3 {
            clear_out = render(away);
        }
        assert_eq!(
            count_highlighted(&clear_out),
            0,
            "moving pointer away must clear hover highlights (is_undo={is_undo})"
        );
    };

    verify_dropdown(true, &app.undo);
    for _ in 0..3 {
        app.do_undo(false);
    }
    assert_eq!(app.undo.depth(), (0, 3));
    verify_dropdown(false, &app.undo);
}

// ============================================================================
// #1147 — English StyleInput translates to "Input" while status bar keeps "Enter"
// ============================================================================

#[test]
fn m5p3c_1147_english_style_input_is_input_while_status_bar_stays_enter() {
    let env = crate::test_env::TestEnv::new("m5p3c-1147-style-input");
    let _restore_lang = env.chinese_controls();

    crate::i18n::set_current_lang(crate::i18n::AppLang::EnUs);
    assert_eq!(
        crate::i18n::tr_ribbon_label("StyleInput", "输入", false),
        "Input",
        "StyleInput cell style must translate to `Input` in English"
    );
    assert_eq!(
        crate::i18n::tr_ribbon_label("StyleInput", "输入", true),
        "Input",
        "StyleInput compact label must also translate to `Input` in English"
    );
    assert_eq!(
        crate::i18n::tr("输入"),
        "Enter",
        "status bar / generic UI `输入` must remain `Enter` in English"
    );

    // Verify actual customUI.xml StyleInput item resolves to "Input".
    let ribbon = crate::ribbon::load();
    let style_label = ribbon
        .tabs
        .iter()
        .flat_map(|t| t.groups.iter())
        .flat_map(|g| g.children.iter())
        .find_map(|node| match node {
            crate::ribbon::Node::Gallery { items, .. } => items
                .iter()
                .find(|it| it.id == "StyleInput")
                .map(|it| crate::i18n::tr_ribbon_label(&it.id, &it.label, false)),
            _ => None,
        })
        .expect("StyleInput gallery item must exist in customUI.xml");
    assert_eq!(style_label, "Input");

    // Verify English status bar mode indicator still displays "Enter" during cell entry.
    let ctx = egui::Context::default();
    let mut app = base_app(&ctx);
    app.app.prefs.lang = crate::i18n::AppLang::EnUs as u8;
    crate::i18n::set_current_lang(crate::i18n::AppLang::EnUs);
    app.begin_edit(Some("123".into()));
    let _ = run_full_app_frame(&mut app, &ctx, vec![], 0.1_f64);
    let out = run_full_app_frame(&mut app, &ctx, vec![], 0.2_f64);
    assert!(
        find_exact_text(&out.shapes, "Enter").is_some(),
        "English status bar entry mode indicator must stay `Enter`"
    );

    // Chinese mode remains "输入".
    crate::i18n::set_current_lang(crate::i18n::AppLang::ZhCn);
    assert_eq!(crate::i18n::tr_ribbon_label("StyleInput", "输入", false), "输入");
}

// ============================================================================
// #1176 — Status bar clears editing-session text on commit/cancel while preserving errors
// ============================================================================

#[test]
fn m5p3c_1176_status_bar_clears_editing_session_text_on_commit_and_cancel() {
    let env = crate::test_env::TestEnv::new("m5p3c-1176-editing-status");
    let _zh = env.chinese_controls();

    for key in [Key::Escape, Key::Enter] {
        let ctx = egui::Context::default();
        let mut app = base_app(&ctx);
        app.sel = (4, 1); // B5
        app.sel_end = app.sel;

        for i in 0..4u32 {
            let _ = run_full_app_frame(&mut app, &ctx, vec![], f64::from(i) * 0.03_f64);
        }
        let _ = run_full_app_frame(&mut app, &ctx, vec![Event::Text("123".into())], 0.2_f64);
        let editing_out = run_full_app_frame(&mut app, &ctx, vec![], 0.4_f64);
        assert!(app.editing.is_some());
        assert!(
            find_exact_text(&editing_out.shapes, "正在编辑 B5").is_some(),
            "while editing B5, editing status should be visible"
        );

        let _ = run_full_app_frame(&mut app, &ctx, vec![key_press(key)], 0.55_f64);
        assert!(app.editing.is_none());
        if key == Key::Enter {
            assert_eq!(app.wb.sheet(0).value(4, 1), Value::Number(123.0_f64));
        } else {
            assert_eq!(app.wb.sheet(0).value(4, 1), Value::Empty);
        }

        for t in [0.8_f64, 6.0_f64] {
            let out = run_full_app_frame(&mut app, &ctx, vec![], t);
            assert!(
                find_exact_text(&out.shapes, "就绪").is_some(),
                "status bar should show 就绪 after {key:?} at t={t}"
            );
            assert!(
                find_exact_text(&out.shapes, "正在编辑 B5").is_none(),
                "stale `正在编辑 B5` must NOT remain painted alongside `就绪` after {key:?} at t={t} (status={:?})",
                app.status
            );
            assert!(
                !app.status.starts_with("正在编辑 "),
                "app.status must clear editing-session text after {key:?}: {:?}",
                app.status
            );
        }
    }

    // Passive confirmation (unchanged cell + Enter) must also clear editing-session text.
    {
        let ctx = egui::Context::default();
        let mut app = base_app(&ctx);
        app.wb.sheet_mut(0).set(4, 1, text_cell("keep"));
        app.sel = (4, 1);
        app.sel_end = (4, 1);
        app.begin_edit(None);
        assert_eq!(app.status, "正在编辑 B5");
        assert!(app.commit_edit(Some((1, 0))));
        assert!(
            !app.status.starts_with("正在编辑 "),
            "passive unchanged commit must clear editing-session status: {:?}",
            app.status
        );
    }

    // Genuine validation errors must be preserved when commit fails.
    {
        let ctx = egui::Context::default();
        let mut app = base_app(&ctx);
        app.wb.sheet_mut(0).dv.push(DataValidation {
            ranges: vec![(4, 1, 4, 1)],
            kind: DvKind::Whole,
            op: DvOp::Between,
            f1: "1".into(),
            f2: "10".into(),
            allow_blank: true,
            show_dropdown: false,
            error_style: DvStyle::Stop,
            show_error: true,
            error_msg: "仅允许 1 到 10 的整数".into(),
            ..Default::default()
        });
        app.sel = (4, 1);
        app.sel_end = (4, 1);
        for i in 0..4u32 {
            let _ = run_full_app_frame(&mut app, &ctx, vec![], f64::from(i) * 0.03_f64);
        }
        let _ = run_full_app_frame(&mut app, &ctx, vec![Event::Text("999".into())], 0.2_f64);
        let _ = run_full_app_frame(&mut app, &ctx, vec![], 0.35_f64);
        let _ = run_full_app_frame(&mut app, &ctx, vec![key_press(Key::Enter)], 0.5_f64);
        let err_out = run_full_app_frame(&mut app, &ctx, vec![], 0.7_f64);
        assert!(app.editing.is_some(), "Stop DV rejection must stay in edit mode");
        assert!(
            app.status.contains("仅允许 1 到 10 的整数"),
            "genuine DV error status must be preserved: {:?}",
            app.status
        );
        assert!(
            collect_texts(&err_out.shapes)
                .iter()
                .any(|(txt, _)| txt.contains("仅允许 1 到 10 的整数")),
            "genuine DV error message must remain visible in status bar"
        );
    }
}
