#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1219_link_commands_visible_with_thirty_sheet_names() {
    let _env = crate::test_env::TestEnv::new("ocr-wizi08");
    let _lang = _env.chinese_controls();
    for q in ["LINK", "SINGLELINK"] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        crate::install_fonts(&ctx);
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        let mut t = 1.;
        let mut render = |a: &mut SheetApp, events| {
            t += 0.05;
            ctx.run(
                egui::RawInput {
                    events,
                    time: Some(t),
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1280., 720.),
                    )),
                    ..Default::default()
                },
                |ctx| a.xlink_dialog(ctx),
            )
        };
        a.wb.links.push(sheetcore::xlinks::ExternalBook {
            index: 1,
            part: "xl/externalLinks/externalLink1.xml".into(),
            target: "sample.xlsx".into(),
            abs: None,
            sheets: (0..if q == "LINK" { 30 } else { 1 })
                .map(|n| format!("分部月度财务工作表{n}"))
                .collect(),
            cache: Default::default(),
            defined_names: Default::default(),
            refreshed: false,
        });
        a.dialogs.formula.xlink_dlg = true;
        for _ in 0..8 {
            let _ = render(&mut a, vec![]);
        }
        let o = render(&mut a, vec![]);

        for name in ["立即同步", "更改源…", "断开"] {
            let r = o
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find_map(|(_, n)| (n.label() == Some(name)).then(|| n.bounds()).flatten())
                .expect(name);
            assert!(
                r.x0 >= 0. && r.x1 <= 1280. && r.x0 < r.x1 && r.y1 <= 720. && r.y0 >= 0.,
                "{name} {r:?}"
            );
        }
        assert_eq!(a.wb.links[0].sheets.len(), if q == "LINK" { 30 } else { 1 });
    }
}
