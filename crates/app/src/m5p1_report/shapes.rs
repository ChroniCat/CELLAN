#![cfg(test)]
use super::*;
use egui::{Event, Modifiers, PointerButton};
use sheetcore::textbox::{ShapeKind, TextBox};

fn left(wb: &Workbook) -> f32 {
    let sheet = wb.sheet(0);
    sheet.textboxes[0].rect_px(&sheet.cols, &sheet.rows).0
}

/// 已保存的工作簿，C3 右侧起有一个矩形，左边在 144 像素处。
fn book(env: &TestEnv, name: &str, ctx: &egui::Context) -> Box<SheetApp> {
    crate::install_fonts(ctx);
    let path = env.path(name);
    let mut wb = Workbook::new_blank();
    let sheet = wb.sheet_mut(0);
    sheet.textboxes.push(TextBox {
        id: 1,
        kind: ShapeKind::Rect,
        fill: Some([155, 120, 75]),
        from: (2, 0, 4, 0),
        to: (6, 0, 12, 0),
        text: "旧".into(),
        name: "矩形".into(),
        ..Default::default()
    });
    sheet.textboxes_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let mut app = open(&path, ctx);
    for _ in 0..4 {
        frame(&mut app, ctx, vec![]);
    }
    assert!(!app.wb.sheet(0).textboxes_dirty);
    app
}

fn button(pos: egui::Pos2, pressed: bool) -> Event {
    Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
}

/// 按住矩形向右拖 97 像素。`release` 为假时停在半空。
fn drag(app: &mut SheetApp, ctx: &egui::Context, release: bool) {
    let hit = app.interaction.last_grid_hit.as_ref().unwrap();
    let sheet = app.wb.sheet(0);
    let at = hit.rect.min
        + hit.header
        + egui::vec2(sheet.cols.pos(4) + 12.0, sheet.rows.pos(7) + 9.0);
    frame(app, ctx, vec![Event::PointerMoved(at)]);
    frame(app, ctx, vec![button(at, true)]);
    frame(app, ctx, vec![Event::PointerMoved(at + egui::vec2(29.0, 0.0))]);
    let stop = at + egui::vec2(97.0, 0.0);
    frame(app, ctx, vec![Event::PointerMoved(stop)]);
    if release {
        frame(app, ctx, vec![Event::PointerMoved(stop), button(stop, false)]);
        for _ in 0..3 {
            frame(app, ctx, vec![]);
        }
    }
}

#[test]
fn m5p1_1151_a_dragged_shape_is_saved_where_it_was_dropped() {
    let env = TestEnv::new("m5p1-1151-drag");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = book(&env, "drag.xlsx", &ctx);
    let start = left(&app.wb);
    drag(&mut app, &ctx, true);
    let moved = left(&app.wb);
    assert!((moved - start - 97.0).abs() < 1.0, "{start} -> {moved}");
    assert_eq!(app.undo.depth(), (1, 0));
    assert!((left(&save(&mut app)) - moved).abs() < 1.0, "重开应在新位置");

    // 存盘后撤销再存、重做再存，文件跟着走。
    assert!(app.apply_undo(false));
    assert!((left(&save(&mut app)) - start).abs() < 1.0);
    assert!(app.apply_undo(true));
    assert!((left(&save(&mut app)) - moved).abs() < 1.0);
}

#[test]
fn m5p1_1151_text_changes_before_a_drag_and_cancelled_drags_are_saved_correctly() {
    let env = TestEnv::new("m5p1-1151-text");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut app = book(&env, "text.xlsx", &ctx);
    app.tb_begin_inline_edit(0);
    app.interaction.tb_inline_edit.as_mut().unwrap().1 = "改".into();
    app.tb_commit_inline_edit();
    for _ in 0..3 {
        frame(&mut app, &ctx, vec![]);
    }
    drag(&mut app, &ctx, true);
    let moved = left(&app.wb);
    let back = save(&mut app);
    assert!((left(&back) - moved).abs() < 1.0);
    assert_eq!(back.sheet(0).textboxes[0].text, "改");

    let ctx = egui::Context::default();
    let mut app = book(&env, "cancel.xlsx", &ctx);
    let start = left(&app.wb);
    drag(&mut app, &ctx, false);
    assert!(app.interaction.tb_drag.is_some());
    frame(
        &mut app,
        &ctx,
        vec![Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }],
    );
    for _ in 0..3 {
        frame(&mut app, &ctx, vec![]);
    }
    assert!((left(&app.wb) - start).abs() < 0.5);
    assert_eq!(app.undo.depth(), (0, 0));
    assert!(!app.wb.dirty && !app.wb.sheet(0).textboxes_dirty, "取消不算修改");
    app.wb.sheet_mut(0).set(0, 0, number(1.0));
    app.wb.dirty = true;
    assert!((left(&save(&mut app)) - start).abs() < 0.5);
}

#[test]
fn m5p1_1151_turning_a_shape_and_the_side_panel_preview_reach_the_file() {
    let env = TestEnv::new("m5p1-1151-turn");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    // 松手提交旋转。预览已经把终态放进模型。
    let mut app = book(&env, "turn.xlsx", &ctx);
    let before = app.wb.sheet(0).textboxes.clone();
    let mut turned = before.clone();
    turned[0].rot_deg = 30.0;
    app.wb.preview_sheet_textboxes_transient(0, turned);
    app.tb_drag_end(crate::TbDrag {
        idx: 0,
        mode: 10,
        start: egui::Pos2::ZERO,
        rect: (0.0, 0.0, 1.0, 1.0),
        before,
        multi_rects: Vec::new(),
        orig_rot_deg: 0.0,
        orig_flip_h: false,
        orig_flip_v: false,
        ctrl_copy_idx: None,
        draw_kind: None,
        hud_text: String::new(),
        screen_space: false,
    });
    assert_eq!(app.undo.depth(), (1, 0));
    let back = save(&mut app);
    assert!((back.sheet(0).textboxes[0].rot_deg - 30.0).abs() < 0.1);

    // 侧栏里拖滑块只是预览，确认时才提交。
    let mut app = book(&env, "panel.xlsx", &ctx);
    let before = app.wb.sheet(0).textboxes.clone();
    let mut wide = before.clone();
    wide[0].line_width_pt = 6.0;
    wide[0].text = "侧栏".into();
    app.wb.preview_sheet_textboxes_transient(0, wide);
    app.dialogs.collab_chart_app.shape_studio_pending_undo = Some((0, "设置形状格式".into(), before));
    app.flush_shape_studio_pending_undo();
    let back = save(&mut app);
    assert!((back.sheet(0).textboxes[0].line_width_pt - 6.0).abs() < 0.1);
    assert_eq!(back.sheet(0).textboxes[0].text, "侧栏");
}
