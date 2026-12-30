#![cfg(test)]
use super::*;
use egui::{Event as E, Pos2};
use sheetcore::{
    model::CellRef,
    notes::{Note, ThreadEntry, ThreadedComment},
};
fn base(ctx: &egui::Context) -> Box<SheetApp> {
    let mut a = SheetApp::new_with_context(ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    a.doc.collab.auto_share = false;
    a.app.autosave = false;
    a.app.prefs.backup_enabled = false;
    a.app.prefs.user_name = "测试甲".into();
    a.app.my_name = "测试甲".into();
    a.app.prefs.name_onboarded = true;
    a
}
fn frame(a: &mut SheetApp, ctx: &egui::Context, mode: u8, events: Vec<E>) -> egui::FullOutput {
    let mut f = eframe::Frame::_new_kittest();
    ctx.run(
        egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(1200., 840.),
            )),
            ..Default::default()
        },
        |ctx| {
            if mode == 1 {
                a.note_dialog(ctx);
            } else if mode == 2 {
                eframe::App::update(a, ctx, &mut f);
            } else {
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| a.draw_grid_pane(ui, ctx, false));
            }
        },
    )
}
fn click(a: &mut SheetApp, ctx: &egui::Context, mode: u8, s: &str) -> Option<egui::FullOutput> {
    for _ in 0..4 {
        let _ = frame(a, ctx, mode, vec![]);
    }
    let mut out = frame(a, ctx, mode, vec![]);
    let pos = out
        .platform_output
        .accesskit_update
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .find_map(|(_, n)| {
            if n.label() == Some(s) {
                n.bounds()
                    .map(|b| egui::pos2((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.))
            } else {
                None
            }
        })
        .or_else(|| {
            out.shapes.iter().find_map(|v| match &v.shape {
                egui::Shape::Text(t) if t.galley.text() == s => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                _ => None,
            })
        })?;
    let _ = frame(a, ctx, mode, vec![E::PointerMoved(pos)]);
    for pressed in [true, false] {
        out = frame(
            a,
            ctx,
            mode,
            vec![
                E::PointerMoved(pos),
                E::PointerButton {
                    pressed,
                    pos,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    Some(out)
}
fn note(a: &mut SheetApp, r: u32, c: u32, s: &str) {
    a.wb.sheets[0].notes.insert(
        CellRef::new(r, c),
        Note {
            r,
            c,
            text: s.into(),
            author: "测试甲".into(),
        },
    );
}

#[test]
fn m5p2d_1049_copy_note_uses_unsaved_draft_and_keeps_replies() {
    let _env = crate::test_env::TestEnv::new("m5p2d-1049");
    for count in 0..=2 {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut a = base(&ctx);
        note(&mut a, 0, 0, "旧金额");
        if count > 0 {
            let entries = ["旧金额", "回复样本"]
                .into_iter()
                .take(count)
                .map(|s| ThreadEntry {
                    id: sheetcore::notes::new_ooxml_guid(),
                    author: "测试甲".into(),
                    timestamp: "2026-12-22T00:00:00Z".into(),
                    text: s.into(),
                })
                .collect();
            a.wb.sheets[0].threads.insert(
                CellRef::new(0, 0),
                ThreadedComment {
                    r: 0,
                    c: 0,
                    resolved: false,
                    entries,
                },
            );
        }
        a.open_note_editor(Some(&ctx));
        a.dialogs.note.note_edit.as_mut().unwrap().2 = "新金额".into();

        let out = click(
            &mut a,
            &ctx,
            1,
            if crate::i18n::is_en() {
                "Copy"
            } else {
                "复制"
            },
        )
        .unwrap();
        let commands = out
            .platform_output
            .commands
            .iter()
            .filter_map(|c| {
                if let egui::OutputCommand::CopyText(text) = c {
                    Some(text)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>();

        assert_eq!(commands.len(), 1);
        let copied = commands[0];
        assert!(
            copied.contains("新金额") && !copied.contains("旧金额"),
            "{copied}"
        );
        assert_eq!(copied.contains("回复样本"), count == 2);
        assert_eq!(
            a.wb.sheet(0).notes.get(&CellRef::new(0, 0)).unwrap().text,
            "旧金额"
        );
        assert!(!a.undo.can_undo());
    }
}
