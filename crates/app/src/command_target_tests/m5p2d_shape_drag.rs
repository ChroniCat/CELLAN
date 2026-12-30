#![cfg(test)]

use super::{TestEnv, Window, Workbook, egui, xlsx};
use egui::{PointerButton::Primary, vec2};
use sheetcore::textbox::{ShapeKind, TextBox};

fn dimensions(book: &Workbook) -> (f32, f32) {
    let sheet = book.sheet(0);
    let (_, _, w, h) = sheet.textboxes[0].rect_px(&sheet.cols, &sheet.rows);
    (w, h)
}

#[test]
fn m5p2d_1289_corner_drag_respects_reopened_shape_lock_and_undo() {
    let env = TestEnv::new("xlsx-drag-shape");
    let _lang = env.chinese_controls();
    for locked in [false, true] {
        let path = env.path(&format!("shape-{locked}.xlsx"));
        let mut w = Window::new(&env);
        w.app.app.my_name = "Editor".into();
        w.app.app.prefs.user_name = "Editor".into();
        let sh = w.app.wb.sheet_mut(0);
        sh.textboxes.push(TextBox {
            id: 1,
            name: "Rect1".into(),
            kind: ShapeKind::Rect,
            fill: Some([95, 161, 193]),
            from: (2, 0, 4, 0),
            to: (6, 0, 12, 0),
            text: "Text".into(),
            lock_aspect: locked,
            ..Default::default()
        });
        sh.textboxes_dirty = true;
        xlsx::save_atomic(&path, &w.app.wb).unwrap();
        w.app.wb = xlsx::load(&path).unwrap();
        w.settle();
        let initial = dimensions(&w.app.wb);
        w.click(w.cell(7, 4), Primary);
        w.settle();
        let hit = w.app.interaction.last_grid_hit.as_ref().unwrap();
        let (x, y, width, height) = w.app.tb_rect_px(&w.app.wb.sheet(0).textboxes[0]);
        let start = hit.rect.min + hit.header + vec2(x + width, y + height);
        let end = start + vec2(96., 6.);
        w.time += 0.6;
        w.pointer(start, Primary, None);
        w.pointer(start, Primary, Some(true));
        w.pointer(start + vec2(24., 1.), Primary, None);
        assert_eq!(w.app.interaction.tb_drag.as_ref().map(|d| d.mode), Some(5));
        w.pointer(end, Primary, None);
        w.pointer(end, Primary, Some(false));
        w.settle();
        assert_eq!(w.app.undo.depth(), (1, 0));
        let resized = dimensions(&w.app.wb);
        assert!(resized.0 > initial.0 + 64.);
        let delta = (resized.0 / resized.1 - initial.0 / initial.1).abs();
        assert_eq!(
            delta < 0.03,
            locked,
            "initial {initial:?}, resized {resized:?}"
        );
        let reopened = w.ctrl_s_and_reopen(&path);
        assert_eq!(reopened.sheet(0).textboxes[0].lock_aspect, locked);
        assert_eq!(dimensions(&reopened), resized);
        w.app.do_undo(false);
        assert_eq!(dimensions(&w.app.wb), initial);
        if locked {
            env.retain_xlsx("calc-1289-locked", &path);
        }
    }
}
