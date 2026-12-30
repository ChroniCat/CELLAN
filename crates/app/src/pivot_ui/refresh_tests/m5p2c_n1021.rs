#![cfg(test)]
use super::*;
fn frame(
    a: &mut SheetApp,
    ctx: &egui::Context,
    width: f32,
    settings: bool,
    events: Vec<egui::Event>,
) -> egui::FullOutput {
    ctx.run(
        egui::RawInput {
            events,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, 1270.),
            )),
            ..Default::default()
        },
        |ctx| {
            if !settings {
                egui::CentralPanel::default().show(ctx, |ui| {
                    ui.spacing_mut().item_spacing = egui::Vec2::ZERO;
                    ui.horizontal(|ui| crate::ribbon::ui::tabs(a, ui));
                    ui.horizontal_top(|ui| crate::ribbon::ui::body(a, ui));
                });
            }
        },
    )
}
fn click(a: &mut SheetApp, ctx: &egui::Context, width: f32, settings: bool, name: &str) -> bool {
    let out = frame(a, ctx, width, settings, vec![]);
    let pos = out
        .platform_output
        .accesskit_update
        .as_ref()
        .unwrap()
        .nodes
        .iter()
        .find_map(|(_, n)| {
            if n.label() == Some(name) {
                n.bounds()
                    .map(|b| egui::pos2((b.x0 + b.x1) as f32 / 2., (b.y0 + b.y1) as f32 / 2.))
            } else {
                None
            }
        })
        .or_else(|| {
            out.shapes.iter().find_map(|v| match &v.shape {
                egui::Shape::Text(t) if t.galley.text() == name => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()).center())
                }
                _ => None,
            })
        });
    let Some(pos) = pos else { return false };
    let _ = frame(
        a,
        ctx,
        width,
        settings,
        vec![egui::Event::PointerMoved(pos)],
    );
    for pressed in [true, false] {
        let _ = frame(
            a,
            ctx,
            width,
            settings,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pressed,
                    pos,
                    button: egui::PointerButton::Primary,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
    }
    true
}

#[test]
fn m5p2c_1021_folded_pivot_gallery_offers_clear_style() {
    let env = TestEnv::new("qcpivui-gallery");
    let _lang = env.chinese_controls();
    for width in [1500., 1100., 1000., 900., 850., 800., 700.] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut a = report_app(false);
        a.app.prefs.compact_ribbon = false;
        a.sel = (1, 0);
        a.sel_end = a.sel;
        a.chrome.ribbon_tab = 104;
        for _ in 0..7 {
            let _ = frame(&mut a, &ctx, width, false, vec![]);
        }
        let out = frame(&mut a, &ctx, width, false, vec![]);
        let labels = out
            .platform_output
            .accesskit_update
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .filter_map(|(_, n)| n.label())
            .collect::<Vec<_>>();
        let button = ["更多透视表样式", "透视表样式", "更多"]
            .into_iter()
            .find(|&s| labels.contains(&s));
        let button = button.expect("style gallery trigger");
        assert!(click(&mut a, &ctx, width, false, button));
        for _ in 0..4 {
            let _ = frame(&mut a, &ctx, width, false, vec![]);
        }
        if button == "更多" {
            assert!(click(&mut a, &ctx, width, false, "透视表样式"));
            for _ in 0..4 {
                let _ = frame(&mut a, &ctx, width, false, vec![]);
            }
        }
        if width == 800. {
            let details = frame(&mut a, &ctx, width, false, vec![]);
            let names = details
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .filter_map(|(_, n)| n.label())
                .collect::<Vec<_>>();
            for preset in sheetcore::pivot_engine::PIVOT_STYLE_GALLERY.iter() {
                assert!(
                    names.iter().any(|name| name.contains(preset.ooxml_name)),
                    "{}",
                    preset.ooxml_name
                );
            }
            let dark = names
                .iter()
                .find(|name| name.contains("PivotStyleDark7"))
                .unwrap();
            assert!(click(&mut a, &ctx, width, false, dark));
            let _ = frame(&mut a, &ctx, width, false, vec![]);
            assert_eq!(
                a.wb.pivots[0].options.style_name.as_deref(),
                Some("PivotStyleDark7")
            );
            continue;
        }
        assert!(
            click(&mut a, &ctx, width, false, "清除样式（无底纹极简线）"),
            "{width} {button}"
        );
        let _ = frame(&mut a, &ctx, width, false, vec![]);
        assert_eq!(
            a.wb.pivots[0].options.style_name.as_deref(),
            Some(""),
            "{width}"
        );
    }
}
