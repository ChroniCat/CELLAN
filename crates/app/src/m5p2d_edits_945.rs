#![cfg(test)]
use super::*;

#[test]
fn m5p2d_945_comments_require_object_permission_even_when_cells_unlocked() {
    let _env = crate::test_env::TestEnv::new("m5p2d-945");
    let ctx = egui::Context::default();
    for count in 1..=2 {
        let mut app = SheetApp::new_with_context(&ctx, None);
        let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
            locked: false,
            ..Default::default()
        });
        let sh = app.wb.sheet_mut(0);
        sh.set_style(0, 0, sid);
        sh.set_style(0, 1, sid);
        let mut prot = sheetcore::protection::SheetProtection::default();
        prot.perms.edit_objects = false;
        sh.protection = Some(prot);
        let ops = [
            json!({"action":"set","cell":"A1","text":"a"}),
            json!({"action":"set","cell":"B1","text":"b"}),
        ];
        let args = json!({"ops":&ops[..count]});
        let before = app.wb.dirty;
        assert_eq!(app.tool_manage_comments(&args).1["ok"], false);
        assert!(app.wb.sheet(0).notes.is_empty() && app.wb.sheet(0).threads.is_empty());
        assert_eq!(app.wb.dirty, before);
        assert!(!app.undo.can_undo());
        app.wb
            .sheet_mut(0)
            .protection
            .as_mut()
            .unwrap()
            .perms
            .edit_objects = true;
        assert_eq!(app.tool_manage_comments(&args).1["ok"], true);
        assert_eq!(app.wb.sheet(0).notes.len(), count);
        assert!(app.undo.can_undo());
    }
}
