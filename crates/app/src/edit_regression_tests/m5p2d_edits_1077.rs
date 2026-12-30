#![cfg(test)]
use super::*;

#[test]
fn m5p2d_1077_vertical_and_rotation_are_exclusive_on_disk_and_undo() {
    let env = crate::test_env::TestEnv::new("m5p2d-1077");
    for (action, angle) in [("TextRotateUp", 45), ("TextRotateDown", -45)] {
        let ctx = egui::Context::default();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.wb.sheets[0].set(0, 0, text("月份"));
        a.ribbon_action("TextVertical", &ctx);
        assert!(a.current_style().vertical_text);
        a.ribbon_action(action, &ctx);
        let st = a.current_style();
        assert_eq!((st.vertical_text, st.rotation), (false, angle));
        let path = env.path(&format!("{action}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        if angle == -45 {
            env.retain_xlsx("edits-1077-rotate", &path);
        }
        let w = sheetcore::xlsx::load(&path).unwrap();
        let saved = w.styles.get(w.sheet(0).style_of(0, 0));
        assert_eq!((saved.vertical_text, saved.rotation), (false, angle));
        a.ribbon_action("TextVertical", &ctx);
        let vertical = a.current_style();
        assert_eq!((vertical.vertical_text, vertical.rotation), (true, 0));
        a.do_undo(false);
        let old = a.current_style();
        assert_eq!((old.vertical_text, old.rotation), (false, angle));
        a.do_undo(false);
        assert!(a.current_style().vertical_text);
    }
}
