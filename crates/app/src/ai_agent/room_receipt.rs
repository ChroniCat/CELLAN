/// Images and data operations use the conditional paste queue. Sheet edits are sent directly
/// and only acquire a history entry when the local replica applies the host echo.
pub(in crate::ai_agent) enum RoomEdit {
    DataOperation {
        doc: u64,
        room: String,
        switch_to: Option<u64>,
    },
    Image {
        doc: u64,
        room: String,
        switch_to: Option<u64>,
    },
    SheetTab {
        doc: u64,
        room: String,
        switch_to: Option<String>,
        /// Identity of the sheet this edit deletes.
        deletes: Option<u64>,
        rejection: Option<String>,
        /// The host accepted a delete or copy. A room keeps no undo step for those.
        done_without_undo: bool,
    },
    CanvasObjects {
        doc: u64,
        room: String,
        switch_to: Option<u64>,
        rejection: Option<String>,
    },
}

impl RoomEdit {
    pub(super) fn poll_sheet(
        &self,
        document: u64,
        connection: Option<&str>,
        undo_id: Option<u64>,
        pending: bool,
    ) -> Option<Result<Option<u64>, String>> {
        let (doc, room, rejection, kind_label) = match self {
            Self::SheetTab {
                doc,
                room,
                rejection,
                ..
            } => (doc, room, rejection, "工作表操作"),
            Self::CanvasObjects {
                doc,
                room,
                rejection,
                ..
            } => (doc, room, rejection, "画布对象操作"),
            Self::Image { .. } | Self::DataOperation { .. } => unreachable!("conditional paste queue"),
        };
        if *doc != document || connection != Some(room.as_str()) {
            return Some(Err(format!(
                "协作会话已变更，无法核实{kind_label}，请先核对工作簿"
            )));
        }
        if undo_id.is_some() || matches!(self, Self::SheetTab { done_without_undo: true, .. }) {
            return Some(Ok(undo_id));
        }
        if let Some(reason) = rejection {
            return Some(Err(reason.clone()));
        }
        if !pending {
            return Some(Err(format!(
                "未获得本次{kind_label}的确认，请重新核对工作簿后再操作"
            )));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::RoomEdit;
    use crate::data_reorder::{sort_apps_with_baseline, until};
    use crate::test_env::TestEnv;
    use serde_json::json;

    #[test]
    fn sheet_switch_refusal_keeps_view_and_reports_failure() {
        let _env = TestEnv::new("ai-sheet-hidden");
        let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
        let mut hidden = sheetcore::model::Sheet::new("Hidden");
        hidden.hidden = true;
        app.wb.sheets.push(hidden);
        let (_, result) = app.tool_manage_sheet(&json!({"op":"switch","name":"Hidden"}));
        assert_eq!(result["ok"], false);
        assert_eq!(app.sheet_idx, 0);
        app.editing = Some(crate::EditState::new("未提交的输入".into()));
        let (_, refused) = app.tool_manage_sheet(&json!({"op":"create","name":"Next"}));
        assert_eq!(refused["ok"], false);
        assert_eq!(app.wb.sheets.len(), 2);
        assert_eq!(app.editing.as_ref().unwrap().buf, "未提交的输入");
        assert!(!app.undo.can_undo());
    }

    #[test]
    fn sheet_receipt_requires_exact_transaction_document_and_connection() {
        let env = TestEnv::new("ai-sheet-id");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |_| {});
        let (_, pending) = guest.tool_manage_sheet(&json!({"op":"create","name":"NewTab"}));
        assert!(pending.get("ok").is_none());
        let id = pending["pending_room_tx"].as_u64().unwrap();
        let room = guest.net.as_ref().unwrap().outbox_session_id();
        let mut edit = RoomEdit::SheetTab {
            doc: guest.doc_uid,
            room,
            switch_to: None,
            deletes: None,
            rejection: None,
            done_without_undo: false,
        };
        assert_eq!(guest.poll_ai_sheet_receipt(&edit, id), None);
        guest.doc.collab.room_lost = true;
        assert!(matches!(
            guest.poll_ai_sheet_receipt(&edit, id),
            Some(Err(_))
        ));
        guest.doc.collab.room_lost = false;
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheets.len() == 2 && g.wb.sheets.len() == 2
        });
        let entry = guest.undo.room_tx_undo_id(id).unwrap();
        assert_eq!(guest.poll_ai_sheet_receipt(&edit, id), Some(Ok(Some(entry))));
        assert!(matches!(
            guest.poll_ai_sheet_receipt(&edit, id ^ 1),
            Some(Err(_))
        ));
        if let RoomEdit::SheetTab { doc, .. } = &mut edit {
            *doc ^= 1;
        }
        assert!(matches!(
            guest.poll_ai_sheet_receipt(&edit, id),
            Some(Err(_))
        ));
        if let RoomEdit::SheetTab { doc, room, .. } = &mut edit {
            *doc = guest.doc_uid;
            room.push_str("-reconnected");
        }
        assert!(matches!(
            guest.poll_ai_sheet_receipt(&edit, id),
            Some(Err(_))
        ));
    }

    #[test]
    fn canvas_object_receipt_requires_exact_transaction_document_and_connection() {
        let env = TestEnv::new("ai-canvas-receipt-id");
        let (mut host, mut guest) = sort_apps_with_baseline(&env, |wb| {
            let sh = wb.sheet_mut(0);
            sh.set(0, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("分类".into()), formula: None });
            sh.set(0, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Text("金额".into()), formula: None });
            sh.set(1, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("东".into()), formula: None });
            sh.set(1, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(10.0), formula: None });
            sh.set(2, 0, sheetcore::model::Cell { value: sheetcore::model::Value::Text("西".into()), formula: None });
            sh.set(2, 1, sheetcore::model::Cell { value: sheetcore::model::Value::Number(25.0), formula: None });
        });
        let (_, pending) = guest.ai_workbook_command(
            "manage_chart",
            &json!({"sheet": "Sheet1", "range": "A1:B3", "operation": "create", "kind": "column", "title": "销售图"}),
        );
        assert_eq!(pending["pending_canvas_objects"], true, "{pending}");
        let id = pending["pending_room_tx"].as_u64().unwrap();
        let room = guest.net.as_ref().unwrap().outbox_session_id();
        let mut edit = RoomEdit::CanvasObjects {
            doc: guest.doc_uid,
            room,
            switch_to: None,
            rejection: None,
        };
        assert_eq!(guest.poll_ai_sheet_receipt(&edit, id), None);
        guest.doc.collab.room_lost = true;
        assert!(matches!(guest.poll_ai_sheet_receipt(&edit, id), Some(Err(_))));
        guest.doc.collab.room_lost = false;
        until(&mut host, &mut guest, |h, g| {
            h.wb.sheet(0).charts.len() == 1 && g.wb.sheet(0).charts.len() == 1
        });
        let entry = guest.undo.room_tx_undo_id(id).unwrap();
        assert_eq!(guest.poll_ai_sheet_receipt(&edit, id), Some(Ok(Some(entry))));
        assert!(matches!(guest.poll_ai_sheet_receipt(&edit, id ^ 1), Some(Err(_))));
        if let RoomEdit::CanvasObjects { doc, .. } = &mut edit {
            *doc ^= 1;
        }
        assert!(matches!(guest.poll_ai_sheet_receipt(&edit, id), Some(Err(_))));
        if let RoomEdit::CanvasObjects { doc, room, .. } = &mut edit {
            *doc = guest.doc_uid;
            room.push_str("-reconnected");
        }
        assert!(matches!(guest.poll_ai_sheet_receipt(&edit, id), Some(Err(_))));
    }
}
