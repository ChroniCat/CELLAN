#![cfg(test)]
use super::*;

#[test]
fn m5p2d_sync_441_undo_preserves_both_hyperlink_destination_parts() {
    use crate::test_env::{FixtureSheets as _, TestEnv};
    use sheetcore::hyperlinks::Hyperlink;
    fn click_link_button(ctx: &egui::Context, app: &mut crate::SheetApp, label: &str) {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(t) => {
                    out.push((t.galley.text().to_owned(), t.pos + t.galley.size() * 0.5));
                }
                egui::Shape::Vec(v) => v.iter().for_each(|s| walk(s, out)),
                _ => {}
            }
        }
        let run = |app: &mut crate::SheetApp, events: Vec<egui::Event>| {
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1024.0, 768.0),
                )),
                events,
                ..Default::default()
            };
            let out = ctx.run(raw, |c| app.hyperlink_dialog(c));
            let mut seen = Vec::new();
            out.shapes.iter().for_each(|s| walk(&s.shape, &mut seen));
            seen
        };
        let _ = run(app, vec![]);
        let seen = run(app, vec![]);
        let pos = seen
            .iter()
            .rfind(|(t, _)| t == label)
            .unwrap_or_else(|| panic!("button `{label}` not found in {seen:?}"))
            .1;
        let _ = run(app, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            let _ = run(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }

    fn confirm(a: &mut SheetApp, ctx: &egui::Context) {
        click_link_button(ctx, a, crate::i18n::pick("确定", "OK"));
        assert!(a.dialogs.cell_sheet.hyper_dlg.is_none(), "{}", a.status);
    }
    let env = TestEnv::new("sync_link_undo");
    env.sc("SC_HOST_ADDR", "127.0.0.1");
    let ctx = egui::Context::default();
    ctx.set_fonts(crate::font_defs());
    for (target, location, external) in [
        ("https://example.invalid/page", "/sheets/1", true),
        ("https://example.invalid/page", "", true),
        ("", "Sheet1!B2", false),
    ] {
        let original = Hyperlink {
            target: target.into(),
            location: location.into(),
            external,
            span: (1, 0),
            tooltip: "before".into(),
            attributes: vec![("display".into(), "test".into())],
        };
        let mut w = Workbook::new_blank();
        w.fixture_sheet_mut(0).set(0, 0, cell_num(42.));
        w.fixture_sheet_mut(0).hyperlinks.insert((0, 0), original.clone());
        let (mut h, mut g, _) = connect_room(w, "link_parts.xlsx", None);
        g.sel = (0, 0);
        g.sel_end = g.sel;
        g.open_hyperlink_dialog();
        g.dialogs.cell_sheet.hyper_dlg.as_mut().unwrap().fields.0 = "https://example.invalid/new".into();
        confirm(&mut g, &ctx);
        poll_until(&mut [&mut h, &mut g], 10000, "new destination", |peers| {
            peers.iter().all(|a| {
                a.wb.sheet(0)
                    .hyperlinks
                    .get(&(0, 0))
                    .is_some_and(|v| v.target == "https://example.invalid/new")
            })
        });
        g.do_undo(false);
        poll_until(
            &mut [&mut h, &mut g],
            10000,
            "restore full external destination",
            |peers| {
                peers
                    .iter()
                    .all(|a| a.wb.sheet(0).hyperlinks.get(&(0, 0)) == Some(&original))
            },
        );
        for a in [&h, &g] {
            assert_eq!(a.wb.sheet(0).value(0, 0), Value::Number(42.));
        }
        let file = env.path(&format!("restored-{external}-{}.xlsx", location.len()));
        sheetcore::xlsx::save_atomic(&file, &h.wb).unwrap();
        let reopened = sheetcore::xlsx::load(&file).unwrap();
        let link = &reopened.sheet(0).hyperlinks[&(0, 0)];
        assert_eq!(link.target, original.target);
        assert_eq!(link.location, original.location);
        assert_eq!(link.span, original.span);
        g.do_undo(true);
        poll_until(&mut [&mut h, &mut g], 10000, "redo new destination", |peers| {
            peers.iter().all(|a| {
                a.wb.sheet(0)
                    .hyperlinks
                    .get(&(0, 0))
                    .is_some_and(|v| v.target == "https://example.invalid/new")
            })
        });
        let after = g.wb.sheet(0).hyperlinks[&(0, 0)].clone();
        g.sel = (1, 0);
        g.sel_end = g.sel;
        g.clear_hyperlinks_in_sel();
        poll_until(&mut [&mut h, &mut g], 10000, "clear via span", |peers| {
            peers.iter().all(|a| a.wb.sheet(0).hyperlinks.is_empty())
        });
        g.do_undo(false);
        poll_until(&mut [&mut h, &mut g], 10000, "undo removal", |peers| {
            peers
                .iter()
                .all(|a| a.wb.sheet(0).hyperlinks.get(&(0, 0)) == Some(&after))
        });
        g.leave_session();
        h.leave_session();
    }
}
