#![cfg(test)]
use super::*;

#[test]
fn m5p2d_1157_copy_invite_dispatches_once_in_both_languages() {
    let _env = crate::test_env::TestEnv::new("m5p2d-1157");
    let old = i18n::current_lang();
    for lang in [i18n::AppLang::ZhCn, i18n::AppLang::EnUs] {
        i18n::set_current_lang(lang);
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let bs = BackstageCtx {
            page: 5,
            wb_path: None,
            wb_title: None,
            has_vba: false,
            sheet_count: 2,
            cell_count: 0,
            link_count: 0,
            file_size_txt: None,
            has_encryption: false,
            has_file_sharing_password: false,
            read_only_recommended: false,
            recent_entries: vec![],
            my_templates: vec![],
            share: Some(BackstageShareInfo {
                state: crate::members_ui::ShareState::Live,
                hosting: true,
                peer_count: 1,
                addr: Some("demo.invalid:8888".into()),
                secret: "sample".into(),
                doc_name: "sample.xlsx".into(),
            }),
        };
        let render = |events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                events,
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440., 900.),
                )),
                ..Default::default()
            };
            ctx.run(raw, |ctx| {
                for action in show_backstage(ctx, &bs, |_, _| {}) {
                    if let BackstageAction::CopyShareInvite(msg) = action {
                        // Match the single platform output in the application dispatcher.
                        ctx.copy_text(msg);
                    }
                }
            })
        };
        let mut point = None;
        let mut labels = vec![];
        for _ in 0..15 {
            let out = render(vec![]);
            labels.clear();
            for (_, n) in &out.platform_output.accesskit_update.as_ref().unwrap().nodes {
                if let Some(label) = n.label() {
                    labels.push(label.to_owned());
                }
                if matches!(n.label(), Some("复制邀请" | "Copy Invite"))
                    && let Some(b) = n.bounds()
                {
                    point = Some(egui::pos2(
                        ((b.x0 + b.x1) / 2.) as f32,
                        ((b.y0 + b.y1) / 2.) as f32,
                    ));
                }
            }
        }

        let pos = point.unwrap_or_else(|| panic!("Missing invite button {labels:?}"));
        let _ = render(vec![egui::Event::PointerMoved(pos)]);
        let mut copies = Vec::new();
        for pressed in [true, false] {
            let out = render(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ]);
            copies.extend(
                out.platform_output
                    .commands
                    .into_iter()
                    .filter_map(|cmd| match cmd {
                        egui::OutputCommand::CopyText(s) => Some(s),
                        _ => None,
                    }),
            );
        }
        assert_eq!(copies.len(), 1);
        assert!(copies[0].contains("sample.xlsx") && copies[0].contains("demo.invalid:8888"));
    }
    i18n::set_current_lang(old);
}
