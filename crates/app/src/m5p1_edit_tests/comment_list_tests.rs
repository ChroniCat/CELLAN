use super::*;
use crate::app_state::RightSidebarSlot;
use sheetcore::{model::CellRef, notes::Note};

const A1: CellRef = CellRef { row: 0, col: 0 };
const B1: CellRef = CellRef { row: 0, col: 1 };

/// Notes on the given cells of A1:B1, which are then merged by a third-party file.
fn merged(env: &TestEnv, ctx: &egui::Context, on: &[(CellRef, &str)]) -> Box<SheetApp> {
    let mut app = super::app(env, ctx);
    let sheet = app.wb.sheet_mut(0);
    for (k, text) in on {
        sheet.notes.insert(*k, Note { r: k.row, c: k.col, text: (*text).into(), author: "同事".into() });
    }
    sheet.notes_dirty = true;
    sheet.merges.push((0, 0, 0, 1));
    app.open_non_ai_sidebar(RightSidebarSlot::Comments);
    app
}

fn text(wb: &sheetcore::Workbook, k: CellRef) -> Option<(String, bool)> {
    let sheet = wb.sheet(0);
    // The mirrored note of a resolved record carries a mark after the text.
    let note = sheet.notes.get(&k)?.text.lines().next()?.to_owned();
    Some((note, sheet.threads.get(&k).is_some_and(|t| t.resolved)))
}

fn some(text: &str, resolved: bool) -> Option<(String, bool)> {
    Some((text.to_owned(), resolved))
}

#[test]
fn m5p1_567_list_buttons_act_on_their_own_record() {
    let env = TestEnv::new("m5p1-567");
    let ctx = egui::Context::default();
    let panel = Screen::new(&ctx, |app, ctx| app.draw_comments_panel(ctx));
    for both in [true, false] {
        let notes = [(A1, "左上角"), (B1, "右侧")];
        let notes = if both { &notes[..] } else { &notes[1..] };
        let (first, nth) = (both.then(|| some("左上角", false)).flatten(), usize::from(both));

        let mut app = merged(&env, &ctx, notes);
        panel.click(&mut app, "标记解决", nth);
        assert_eq!((text(&app.wb, A1), text(&app.wb, B1)), (first.clone(), some("右侧", true)));
        let path = env.path(&format!("resolved-{both}.xlsx"));
        sheetcore::xlsx::save(&path, &app.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!((text(&disk, A1), text(&disk, B1)), (first.clone(), some("右侧", true)));
        assert!(app.apply_undo(false));
        assert_eq!((text(&app.wb, A1), text(&app.wb, B1)), (first.clone(), some("右侧", false)));

        let mut app = merged(&env, &ctx, notes);
        panel.click(&mut app, "删除", nth);
        panel.click(&mut app, "确认删除", 0);
        assert_eq!((text(&app.wb, A1), text(&app.wb, B1)), (first.clone(), None));
        let path = env.path(&format!("deleted-{both}.xlsx"));
        sheetcore::xlsx::save(&path, &app.wb).unwrap();
        let disk = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!((text(&disk, A1), text(&disk, B1)), (first.clone(), None));
        assert!(app.apply_undo(false));
        assert_eq!((text(&app.wb, A1), text(&app.wb, B1)), (first, some("右侧", false)));
    }
}

#[test]
fn m5p1_567_a_covered_record_is_not_edited_or_pinned_through_the_top_left_cell() {
    let env = TestEnv::new("m5p1-567-covered");
    let ctx = egui::Context::default();
    let panel = Screen::new(&ctx, |app, ctx| app.draw_comments_panel(ctx));
    for both in [true, false] {
        let notes = [(A1, "左上角"), (B1, "右侧")];
        let notes = if both { &notes[..] } else { &notes[1..] };
        for button in ["编辑", "固定"] {
            let mut app = merged(&env, &ctx, notes);
            panel.click(&mut app, button, usize::from(both));
            assert!(app.dialogs.note.note_edit.is_none(), "{button}：不得打开左上角的批注");
            assert!(app.doc.comments.pinned_comments.is_empty(), "{button}：不得固定左上角的批注");
            assert!(app.status.contains("取消合并"), "{button}：{}", app.status);
        }
        if both {
            // The visible record still opens and pins.
            let mut app = merged(&env, &ctx, notes);
            panel.click(&mut app, "固定", 0);
            assert_eq!(app.doc.comments.pinned_comments.iter().map(|p| p.1).collect::<Vec<_>>(), [A1]);
            panel.click(&mut app, "编辑", 0);
            assert!(app.dialogs.note.note_edit.is_some());
        }
    }
}
