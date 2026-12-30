#![cfg(test)]

use super::tests::{MockLlmServer, poll_until_done, runtime_app};
use super::*;
use crate::test_env::TestEnv;
use egui::{Event, FullOutput, Modifiers, PointerButton, Pos2, Rect, Shape};

fn text_pos(out: &FullOutput, text: &str) -> Option<Pos2> {
    fn find(shape: &Shape, clip: Rect, text: &str) -> Option<Pos2> {
        match shape {
            Shape::Text(t) if t.galley.text() == text => {
                let visible = t.visual_bounding_rect().intersect(clip);
                visible.is_positive().then(|| visible.center())
            }
            Shape::Vec(v) => v.iter().find_map(|s| find(s, clip, text)),
            _ => None,
        }
    }
    out.shapes
        .iter()
        .find_map(|s| find(&s.shape, s.clip_rect, text))
}

#[derive(PartialEq, Eq)]
enum Target {
    Original,
    Other,
    Back,
}

fn check_error_card(target: Target) {
    let env = TestEnv::new("m5p2c-retry-card");
    let _lang = env.chinese_controls();
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let server = MockLlmServer::bind();
    let mut a = runtime_app(&ctx, &server.base_url);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.app.autosave = false;
    a.app.prefs.autorecover = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.name_onboarded = true;
    a.doc.collab.auto_share = false;
    a.ai.open = true;
    let uid = a.doc_uid;
    let mut frame = eframe::Frame::_new_kittest();
    let mut time = 0.;
    let mut draw = |app: &mut SheetApp, events: Vec<Event>| {
        time += 0.05;
        ctx.run(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1440., 1040.))),
                events,
                time: Some(time),
                ..Default::default()
            },
            |ctx| eframe::App::update(app, ctx, &mut frame),
        )
    };
    for _ in 0..5 {
        let _ = draw(&mut a, vec![]);
    }
    let prior = "查看原表数据";
    let wire = "private prior wire";
    a.start_ai_prompt_with_options(prior.into(), Some(wire.into()), false);
    let (stream, request) = server.accept(&mut a, &ctx);
    assert!(request.to_string().contains(wire));
    MockLlmServer::send_sse(
        stream,
        serde_json::json!({"error":{"message":"temporary failure"}}),
    );
    poll_until_done(&mut a, &ctx);
    assert!(a.can_retry_ai_round_ui());
    let error = a.ai.messages.last().unwrap().error.clone().unwrap();
    if target != Target::Original {
        a.open_in_new_tab(std::path::PathBuf::new());
        a.poll_ai(&ctx);
        assert_ne!(a.doc_uid, uid);
        if target == Target::Back {
            a.switch_tab(0);
            a.poll_ai(&ctx);
            assert_eq!(a.doc_uid, uid);
        }
        assert!(!a.can_retry_ai_round_ui());
    }
    a.ai.open = true;
    let draft = "尚未发送的提问  ";
    a.ai.draft = draft.into();
    let image = crate::ai_runtime::protocol::ImageAttachment {
        label: "draft.png".into(),
        mime_type: "image/png".into(),
        base64_data: "iVBORw0KGgo=".into(),
    };
    let doc = a.doc_uid;
    a.ai.push_pending_image(doc, image.clone());
    let attachment = env.path("draft.csv");
    if target != Target::Original {
        std::fs::write(&attachment, "x\n42").unwrap();
        a.ai.add_sandbox_mount(doc, attachment.clone());
    }
    let state = (
        a.doc_uid,
        a.doc_gen,
        a.undo.depth(),
        a.wb.dirty,
        a.ai.messages.len(),
    );
    for _ in 0..10 {
        let _ = draw(&mut a, vec![]);
    }
    let out = draw(&mut a, vec![]);
    assert!(a.ai.ai_panel_rect.is_some());
    let retry = text_pos(&out, "重试");
    let restore = text_pos(&out, "带回草稿");
    if let Some(pos) = retry.or(restore) {
        let _ = draw(&mut a, vec![Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = draw(
                &mut a,
                vec![Event::PointerButton {
                    pos,
                    pressed,
                    button: PointerButton::Primary,
                    modifiers: Modifiers::NONE,
                }],
            );
        }
    }
    if target == Target::Original {
        assert!(retry.is_some() && restore.is_none());
        assert!(a.ai.busy, "a valid click still retries the original turn");
        let (stream, again) = server.accept(&mut a, &ctx);
        assert!(again.to_string().contains(wire));
        assert!(!again.to_string().contains(&image.base64_data));
        MockLlmServer::send_text(stream, "已完成");
        poll_until_done(&mut a, &ctx);
        assert_eq!(a.ai.draft, draft);
    } else {
        assert!(
            !a.ai.busy,
            "error card sent a new turn; pending images = {}, messages = {}",
            a.ai.pending_images.len(),
            a.ai.messages.len()
        );
        assert_eq!(
            state,
            (
                a.doc_uid,
                a.doc_gen,
                a.undo.depth(),
                a.wb.dirty,
                a.ai.messages.len()
            )
        );
        assert_eq!(a.ai.messages.last().unwrap().error.as_ref(), Some(&error));
        assert_eq!(a.ai.sandbox_mounts, [attachment]);
        assert!(retry.is_none());
        if target == Target::Back {
            assert!(restore.is_some());
            assert_eq!(a.ai.draft, format!("{draft}\n{prior}"));
            assert!(!a.ai.draft.contains(wire));
        } else {
            assert!(restore.is_none());
            assert_eq!(a.ai.draft, draft);
        }
    }
    assert_eq!(a.ai.pending_images.len(), 1);
    assert_eq!(a.ai.pending_images[0].base64_data, image.base64_data);
    assert_eq!(a.ai.pending_images_doc_uid, Some(doc));
}

#[test]
fn m5p2c_855_retry_card_reuses_only_the_valid_turn_and_preserves_new_images() {
    check_error_card(Target::Original)
}

#[test]
fn m5p2c_855_retry_card_never_sends_a_previous_workbooks_request() {
    check_error_card(Target::Other)
}

#[test]
fn m5p2c_855_retry_card_restores_visible_text_only_after_returning_to_original_book() {
    check_error_card(Target::Back)
}
