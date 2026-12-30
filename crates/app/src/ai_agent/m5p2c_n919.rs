#![cfg(test)]
use super::*;

#[test]
fn m5p2c_919_ask_selection_appends_to_unsent_draft_without_sending() {
    let _env = crate::test_env::TestEnv::new("ask-selection-draft");
    for busy in [false, true] {
        for draft in ["", "核对本月税率，保留原列\n保留尾部空格  "] {
            let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            a.sel = (1, 1);
            a.sel_end = (1, 1);
            a.ai.busy = busy;
            a.ai.draft = draft.into();
            let before = a.ai.messages.len();
            a.invoke_ai_quick_action(crate::ai_quick_actions::AiQuickKind::AskWithSelection);
            assert!(
                a.ai.draft.starts_with(draft),
                "busy={busy} draft={}",
                a.ai.draft
            );
            assert!(a.ai.draft.contains("B2"));
            assert_eq!(a.ai.messages.len(), before);
            assert!(a.ai.request_input_focus);
            assert_eq!(a.ai.busy, busy);
        }
    }
}
