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
