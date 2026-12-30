#![cfg(test)]

use super::*;
#[test]
fn composer_retries_saving_the_active_mode_after_a_write_failure() {
    use std::os::windows::fs::OpenOptionsExt;
    let env = crate::test_env::TestEnv::new("ocr-pref07");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a.ai.open = true;
    a.ai.cfg.execution_mode = AiExecutionMode::Confirm;
    a.ai.persisted_exec_mode = AiExecutionMode::Confirm;
    a.ai.cfg.try_save().unwrap();
    let file = crate::update::app_dir_opt().unwrap().join("ai.ini");
    assert!(file.starts_with(env.profile()) && file.exists());
    fn click(a: &mut SheetApp, ctx: &egui::Context, label: &str) {
        fn search(s: &egui::Shape, txt: &str) -> Option<egui::Pos2> {
            match s {
                egui::Shape::Text(t) if t.galley.text() == txt => {
                    Some(t.visual_bounding_rect().center())
                }
                egui::Shape::Vec(v) => v.iter().find_map(|s| search(s, txt)),
                _ => None,
            }
        }
        let mut pos = None;
        for i in 0..6 {
            let mut inp = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1400., 900.),
                )),
                ..Default::default()
            };
            if i >= 3 {
                let Some(p) = pos else { break };
                inp.events.push(egui::Event::PointerMoved(p));
                if i >= 4 {
                    inp.events.push(egui::Event::PointerButton {
                        pos: p,
                        button: egui::PointerButton::Primary,
                        pressed: i == 4,
                        modifiers: Default::default(),
                    })
                }
            }
            let out = ctx.run(inp, |ctx| a.draw_ai_panel(ctx));
            pos = out.shapes.iter().find_map(|s| search(&s.shape, label));
        }

        assert!(pos.is_some(), "{label}");
    }
    click(&mut a, &ctx, "自动");
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Auto);
    let guard = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(&file)
        .unwrap();
    click(&mut a, &ctx, "手动");
    assert!(a.ai.cfg.try_save().is_err());
    drop(guard);
    assert_eq!(a.ai.cfg.execution_mode, AiExecutionMode::Confirm);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Auto);
    assert_eq!(a.ai.persisted_exec_mode, AiExecutionMode::Auto);
    assert!(a.ai.status_hint.contains("重试"));
    click(&mut a, &ctx, "手动");
    assert_eq!(a.ai.persisted_exec_mode, AiExecutionMode::Confirm);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);
    a.set_ai_execution_mode_with_persist(AiExecutionMode::Auto, false, &ctx);
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Confirm);
    click(&mut a, &ctx, "自动");
    assert_eq!(AiConfig::load().execution_mode, AiExecutionMode::Auto);
}
