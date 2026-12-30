#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1173_dedup_long_headers_keep_both_columns_and_actions_visible() {
    let _env = crate::test_env::TestEnv::new("ocr-dlg08");
    let _lang = _env.chinese_controls();
    use crate::test_env::FixtureSheets as _;
    let act = "RemoveDuplicates";
    let ctx = egui::Context::default();
    ctx.enable_accesskit();
    crate::install_fonts(&ctx);
    let mut a = SheetApp::new_with_context(&ctx, None);
    a.workspace.show_start = false;
    a.workspace.has_open_workbook = true;
    let mut frame = eframe::Frame::_new_kittest();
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
            |ctx| eframe::App::update(a, ctx, &mut frame),
        )
    };
    for _ in 0..3 {
        let _ = render(&mut a, vec![]);
    }
    for c in 0..4 {
        let name = format!("H{c}-{}", "年末合计".repeat(if c == 0 { 40 } else { 1 }));
        a.wb.fixture_sheet_mut(0).set(
            0,
            c,
            Cell {
                value: Value::Text(name.into()),
                formula: None,
            },
        );
        for i in 1..4 {
            a.wb.fixture_sheet_mut(0).set(
                i,
                c,
                Cell {
                    value: Value::Number(i as f64),
                    formula: None,
                },
            );
        }
    }
    a.sel_end = (3, 3);
    a.ribbon_action(act, &ctx);
    for _ in 0..8 {
        let _ = render(&mut a, vec![]);
    }
    let o = render(&mut a, vec![]);

    assert!(a.dialogs.data.dedup_dlg.as_ref().unwrap().header);
    let mut headers = 0;
    let mut commands = std::collections::HashSet::new();
    for (_, node) in &o.platform_output.accesskit_update.as_ref().unwrap().nodes {
        let Some(label) = node.label() else { continue };
        if label.contains(" 列（") {
            headers += 1;
        } else if ["执行", "取消", "数据包含标题"].contains(&label) {
            commands.insert(label);
        } else {
            continue;
        }
        let r = node.bounds().unwrap();
        assert!(
            r.x0 >= 0. && r.x1 <= 1280. && r.x0 < r.x1 && r.y1 <= 720. && r.y0 >= 0.,
            "{label} {r:?}"
        );
    }
    assert_eq!((headers, commands.len()), (4, 3));
}
