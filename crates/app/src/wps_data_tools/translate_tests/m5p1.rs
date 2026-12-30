#![cfg(test)]
use super::*;

/// 依次用给定的正文回答每个请求。
fn replies(bodies: Vec<&'static str>) -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        for body in bodies {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = read_http_request_body(&mut stream);
            send_sse_text(&mut stream, body);
        }
    });
    (port, handle)
}

fn sheet_text(app: &SheetApp) -> [String; 2] {
    [0, 1].map(|r| app.wb.display_cell(0, r, 0))
}

fn started(app: &mut SheetApp, ctx: &egui::Context, first: &str, second: &str, port: u16) -> ToolsDialog {
    app.wb.sheets[0].set(0, 0, wps_data::text_cell(first));
    app.wb.sheets[0].set(1, 0, wps_data::text_cell(second));
    app.ai.cfg = loopback_ai_config(port);
    app.sel = (0, 0);
    app.sel_end = (1, 0);
    app.ribbon_action("TranslateCells", ctx);
    let mut dlg = app.dialogs.data.wps_data_dialog.take().expect(&app.status);
    let panel = dlg.translate.as_mut().unwrap();
    panel.settle_collect(&app.split_view(), app.sheet_idx, &app.sel_rects());
    panel.start_translation(&app.split_view(), app.sheet_idx, &app.sel_rects()).unwrap();
    panel.wait_translation();
    dlg
}

#[test]
fn m5p1_868_blank_replies_leave_the_original_words_and_no_history() {
    let _env = TestEnv::new("m5p1-868-blank");
    let ctx = egui::Context::default();
    for body in [r#"{"0": ""}"#, r#"{"0": "  "}"#, "{\"0\": \"\\u3000\\n\"}"] {
        let mut app = new_app(&ctx);
        let (port, server) = replies(vec![body]);
        let mut dlg = started(&mut app, &ctx, "应收账款", "应收账款", port);
        server.join().unwrap();
        let panel = dlg.translate.as_mut().unwrap();
        assert_eq!(panel.translated_unique_count(), 0, "{body}");
        assert_eq!(panel.batch_error_count(), 1, "要提示这批没有译文");
        assert!(panel.check_can_apply(&app.split_view(), 0).is_err());
        // 手工填几个空格也不算译文。
        panel.set_preview_edit(0, "   ");
        assert_eq!(panel.translated_unique_count(), 0);
        assert!(panel.build_commit(&app.split_view(), 0).is_err());
        assert_eq!(sheet_text(&app), ["应收账款", "应收账款"]);
        assert_eq!(app.undo.depth(), (0, 0));
        assert!(!app.wb.dirty);
        // 填入真正的译文后照常写入，一步撤销。
        let panel = dlg.translate.as_mut().unwrap();
        panel.set_preview_edit(0, "Accounts receivable");
        let commit = panel.build_commit(&app.split_view(), 0).unwrap();
        app.commit_translate(dlg.document, commit).unwrap();
        assert_eq!(sheet_text(&app), ["Accounts receivable"; 2]);
        assert_eq!(app.undo.depth(), (1, 0));
        assert!(app.apply_undo(false));
        assert_eq!(sheet_text(&app), ["应收账款", "应收账款"]);
    }
}

#[test]
fn m5p1_870_a_batch_numbered_from_one_changes_nothing_and_can_be_retried() {
    let env = TestEnv::new("m5p1-870-numbering");
    let ctx = egui::Context::default();
    let mut app = new_app(&ctx);
    let (port, server) = replies(vec![
        r#"{"1": "Accounts receivable", "2": "Accounts payable"}"#,
        r#"{"0": "Accounts receivable", "1": "Accounts payable"}"#,
    ]);
    let mut dlg = started(&mut app, &ctx, "应收账款", "应付账款", port);
    let panel = dlg.translate.as_mut().unwrap();
    assert_eq!(panel.translated_unique_count(), 0, "编号对不上时一条也不能采用");
    assert_eq!(panel.batch_error_count(), 1);
    assert!(panel.check_can_apply(&app.split_view(), 0).is_err());
    assert_eq!(sheet_text(&app), ["应收账款", "应付账款"]);
    assert_eq!(app.undo.depth(), (0, 0));

    panel.retry_missing().unwrap();
    panel.wait_translation();
    server.join().unwrap();
    assert_eq!(panel.translated_unique_count(), 2);
    let commit = panel.build_commit(&app.split_view(), 0).unwrap();
    app.commit_translate(dlg.document, commit).unwrap();
    let saved = env.path("translated.xlsx");
    sheetcore::xlsx::save_atomic(&saved, &app.wb).unwrap();
    let back = sheetcore::xlsx::load(&saved).unwrap();
    assert_eq!(back.sheet(0).value(0, 0), Value::text("Accounts receivable"));
    assert_eq!(back.sheet(0).value(1, 0), Value::text("Accounts payable"));
}
