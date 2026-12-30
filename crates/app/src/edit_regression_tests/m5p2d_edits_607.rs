#![cfg(test)]
use super::*;

#[test]
fn m5p2d_607_repeat_remembers_unmerge_and_centers_in_one_transaction() {
    let _env = crate::test_env::TestEnv::new("m5p2d-607");
    let ctx = egui::Context::default();
    for discard in [false, true] {
        let mut a = SheetApp::new_with_context(&ctx, None);
        for r in 0..3 {
            a.wb.sheets[0].set(r, 0, number((r + 1) as f64));
        }
        if discard {
            a.wb.sheets[0].set(0, 1, text("保留"));
        }
        a.sel = (0, 0);
        a.sel_end = (0, 1);
        a.ribbon_action("MergeCenter", &ctx);
        if discard {
            assert!(a.resolve_merge_pending(
                small_dialogs::workspace_info::MergeConfirmChoice::ConfirmDiscard
            ));
        }
        assert_eq!(a.undo.depth().0, 1);
        assert_eq!(a.current_style().halign, 2);
        a.sel = (1, 0);
        a.sel_end = (1, 1);
        a.repeat_last_action(&ctx);
        assert_eq!(a.wb.sheet(0).merge_at(1, 0), Some((1, 0, 1, 1)));
        assert_eq!(a.current_style().halign, 2);
        assert_eq!(a.undo.depth().0, 2);
        a.do_undo(false);
        assert!(a.wb.sheet(0).merge_at(1, 0).is_none());
        a.do_undo(false);
        assert!(a.wb.sheet(0).merge_at(0, 0).is_none());
        if discard {
            assert_eq!(a.wb.sheet(0).value(0, 1), Value::text("保留"));
        }
    }
    let mut a = app();
    a.wb.sheets[0].merge_range(0, 0, 0, 1);
    a.sel = (0, 0);
    a.sel_end = (0, 1);
    a.ribbon_action("UnmergeCells", &ctx);
    assert!(a.wb.sheet(0).merge_at(0, 0).is_none());
    let before = a.undo.depth();
    a.sel = (1, 0);
    a.sel_end = (1, 1);
    a.repeat_last_action(&ctx);
    assert!(a.wb.sheet(0).merge_at(1, 0).is_none());
    assert_eq!(a.undo.depth(), before);
}
