#![cfg(test)]

use super::*;
use crate::test_env::TestEnv;
fn frame(ctx: &egui::Context, a: &mut SheetApp, ev: Vec<egui::Event>) -> egui::FullOutput {
    ctx.set_fonts(crate::font_defs());
    ctx.run(
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1800., 1500.),
            )),
            events: ev,
            ..Default::default()
        },
        |ctx| {
            if a.dialogs.page_setup.hf_dlg {
                a.draw_modern_header_footer_dialog(ctx)
            } else {
                a.draw_print_studio(ctx)
            }
        },
    )
}
fn button(o: &egui::FullOutput, n: &str) -> Option<egui::Pos2> {
    fn walk(s: &egui::Shape, n: &str) -> Option<egui::Pos2> {
        match s {
            egui::Shape::Text(t) if t.galley.text() == n => Some(t.pos + t.galley.size() * 0.5),
            egui::Shape::Vec(v) => v.iter().find_map(|s| walk(s, n)),
            _ => None,
        }
    }
    o.shapes.iter().find_map(|s| walk(&s.shape, n))
}

fn press(c: &egui::Context, a: &mut SheetApp, n: &str) -> bool {
    for _ in 0..4 {
        let _ = frame(c, a, vec![]);
    }
    let Some(pos) = button(&frame(c, a, vec![]), n) else {
        return false;
    };

    let _ = frame(c, a, vec![egui::Event::PointerMoved(pos)]);
    for pressed in [true, false] {
        let _ = frame(
            c,
            a,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: Default::default(),
                },
            ],
        );
    }
    true
}

#[test]
fn m5p2d_1454_header_escaped_ampersands_survive_ok_cancel_and_footer_only_save() {
    let e = TestEnv::new("m5p2d-1454");
    e.sc("SC_AUTO_SHARE", "0");
    let tr = crate::i18n::pick;
    let raw = "&LACME &&Ltd&CACME &&Co.&RNet &&Revenue";
    assert_eq!(
        split_hf_zones(raw),
        ["ACME &&Ltd", "ACME &&Co.", "Net &&Revenue"]
    );
    assert_eq!(
        split_hf_zones("&CACME &&&RPage &P"),
        ["", "ACME &&", "Page &P"]
    );
    for step in ["cancel", "noop", "footer"] {
        let ctx = egui::Context::default();
        let mut prefs = crate::ui_prefs::UiPrefs::default();
        prefs.user_name = "synthetic".into();
        let mut a = crate::SheetApp::new_with_prefs(&ctx, None, Some(prefs));
        a.workspace.detached_canvas = false;
        a.print_studio.printers_requested = true;
        let s = a.wb.sheet_mut(0);
        s.set(
            0,
            0,
            sheetcore::Cell {
                value: sheetcore::Value::Number(389.),
                formula: None,
            },
        );
        s.page.header = raw.to_owned();
        s.page.first_header = "&CFIRST &&Co.".into();
        s.page.even_header = "&REVEN &&Ltd".into();
        s.page.different_first_page = true;
        s.page.different_odd_even = true;
        let file = e.path(&format!("first-{step}.xlsx"));
        sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
        a.wb = sheetcore::xlsx::load(&file).unwrap();
        assert_eq!(a.wb.sheet(0).page.header, raw);
        a.dialogs.page_setup.hf_dlg = true;
        if step == "footer" {
            assert!(press(
                &ctx,
                &mut a,
                tr("标准页码（第 1 页 / 共 N 页）", "Page 1 of N")
            ));
        }
        assert!(press(
            &ctx,
            &mut a,
            if step == "cancel" {
                tr("取消", "Cancel")
            } else {
                tr("确定", "OK")
            }
        ));
        assert!(!a.dialogs.page_setup.hf_dlg);
        let out = e.path(&format!("saved-{step}.xlsx"));
        sheetcore::xlsx::save_atomic(&out, &a.wb).unwrap();
        let copy = sheetcore::xlsx::load(&out).unwrap();
        let page = &copy.sheet(0).page;
        assert_eq!(page.header, raw);
        assert_eq!(page.first_header, "&CFIRST &&Co.");
        assert_eq!(page.even_header, "&REVEN &&Ltd");
        assert_eq!(
            header_parts_with_ctx(&page.header, 1, 1, None),
            header_parts_with_ctx(raw, 1, 1, None)
        );
        assert_eq!(!page.footer.is_empty(), step == "footer");
        if step == "footer" {
            e.retain_xlsx("calc-1454-hf", &out);
        }
    }
}

use crate::test_env::FixtureSheets;

#[test]
fn m5p2c_header_dialog_merges_only_edited_zones_and_undo_keeps_newer_page_settings() {
    let env = TestEnv::new("m5p2c-hf-merge");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.print_studio.printers_requested = true;
    a.wb.fixture_sheet_mut(0).page.header = "&L  Old  &RRef".into();
    a.dialogs.page_setup.hf_dlg = true;
    let _ = frame(&ctx, &mut a, vec![]);
    let d = a.print_studio.hf_draft.as_mut().unwrap();
    d.header[2] = "Invoice".into();
    d.footer[1] = "&P".into();
    let peer = &mut a.wb.fixture_sheet_mut(0).page;
    peer.header = "&L  New &&Co.  &RRef".into();
    peer.even_footer = "&RPeer".into();
    peer.different_odd_even = true;
    peer.landscape = true;
    let concurrent = peer.clone();
    let depth = a.undo.depth();
    assert!(press(&ctx, &mut a, crate::i18n::pick("确定", "OK")));
    let mut merged = concurrent.clone();
    merged.header = "&L  New &&Co.  &RInvoice".into();
    merged.footer = "&C&P".into();
    assert_eq!(a.wb.sheet(0).page.header, merged.header);
    assert_eq!(a.wb.sheet(0).page, merged);
    assert!(!a.dialogs.page_setup.hf_dlg);
    assert_eq!(a.undo.depth(), (depth.0 + 1, 0));
    assert!(a.apply_undo(false));
    assert_eq!(a.wb.sheet(0).page, concurrent);
    assert!(a.apply_undo(true));
    assert_eq!(a.wb.sheet(0).page, merged);
    let file = env.path("header-merge.xlsx");
    sheetcore::xlsx::save_atomic(&file, &a.wb).unwrap();
    let loaded = sheetcore::xlsx::load(&file).unwrap();
    assert_eq!(loaded.sheet(0).page.header, merged.header);
    assert_eq!(loaded.sheet(0).page.even_footer, merged.even_footer);
}

#[test]
fn m5p2c_header_dialog_conflicting_zone_preserves_the_draft_and_the_whole_page() {
    let env = TestEnv::new("m5p2c-hf-conflict");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.print_studio.printers_requested = true;
    a.dialogs.page_setup.hf_dlg = true;
    let _ = frame(&ctx, &mut a, vec![]);
    let d = a.print_studio.hf_draft.as_mut().unwrap();
    d.different_first = true;
    d.footer[1] = "Mine".into();
    d.first_header[0] = "Invoice".into();
    a.wb.fixture_sheet_mut(0).page.first_header = "&LPeer".into();
    let newer = a.wb.sheet(0).page.clone();
    let state = (a.undo.depth(), a.wb.dirty);
    assert!(press(&ctx, &mut a, crate::i18n::pick("确定", "OK")));
    assert_eq!(a.wb.sheet(0).page.first_header, newer.first_header);
    assert_eq!(a.wb.sheet(0).page, newer);
    assert_eq!((a.undo.depth(), a.wb.dirty), state);
    assert!(a.dialogs.page_setup.hf_dlg);
    assert_eq!(a.print_studio.hf_draft.as_ref().unwrap().footer[1], "Mine");
    assert!(press(&ctx, &mut a, crate::i18n::pick("取消", "Cancel")));
    assert_eq!(a.wb.sheet(0).page, newer);
}

#[test]
fn m5p2c_header_dialog_matching_and_untouched_fields_do_not_create_history() {
    let env = TestEnv::new("m5p2c-hf-noop");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = egui::Context::default();
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.print_studio.printers_requested = true;
    a.dialogs.page_setup.hf_dlg = true;
    let _ = frame(&ctx, &mut a, vec![]);
    a.print_studio.hf_draft.as_mut().unwrap().header[1] = "Invoice".into();
    let page = &mut a.wb.fixture_sheet_mut(0).page;
    page.header = "Invoice".into();
    page.footer = "&R  Peer  ".into();
    page.different_first_page = true;
    let newer = page.clone();
    let state = (a.undo.depth(), a.wb.dirty);
    assert!(press(&ctx, &mut a, crate::i18n::pick("确定", "OK")));
    assert!(!a.dialogs.page_setup.hf_dlg);
    assert_eq!(a.wb.sheet(0).page, newer);
    assert_eq!((a.undo.depth(), a.wb.dirty), state);
}
