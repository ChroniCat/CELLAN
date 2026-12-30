#![cfg(test)]

use super::*;
#[test]
fn m5p2a_l_1167_moving_down_one_group_does_not_skip_an_interleaved_rule() {
    use crate::SheetApp;
    use egui::{Event as E, Modifiers as M, accesskit::Role};
    use sheetcore::cf::{self, CfBlock, CfKind, CfRule, CfStats, Dxf};
    let env = crate::test_env::TestEnv::new("ocr-cfrank08");
    let block = |c: u32, dxf: usize, priority: u32| CfBlock {
        ranges: vec![(0, c, 0, c)],
        rules: vec![CfRule {
            kind: CfKind::Blanks { blank: false, dxf },
            stop: true,
            priority,
        }],
        pivot: false,
    };
    let read = |w: &Workbook| {
        let sh = w.sheet(0);
        let cf = &sh.cf;
        let g = cf_united_rule_groups(&cf.blocks, &cf.dxfs, &sh.name);
        let order = g
            .iter()
            .map(|g| {
                let (i, j) = g.primary;
                let rule = &cf.blocks[i].rules[j];
                format!(
                    "{}:{:?}",
                    format_cf_union_ranges(&g.ranges),
                    rule.kind.dxf_id()
                )
            })
            .collect::<Vec<_>>();
        let color = cf::overlay_at(cf, &CfStats::default(), sh, 0, 0, |_, _, _| false).fill;
        (order, color)
    };
    for case in ["interleaved", "adjacent"] {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut a = SheetApp::new_with_context(&ctx, None);
        a.workspace.show_start = false;
        a.workspace.has_open_workbook = true;
        a.doc.collab.auto_share = false;
        a.app.autosave = false;
        a.app.prefs.backup_enabled = false;
        let sh = a.wb.sheet_mut(0);
        let sid = sh.identity;
        for c in 0..4 {
            sh.set(
                0,
                c,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(9.),
                    formula: None,
                },
            );
        }
        let cf = &mut sh.cf;
        cf.dxfs = [[255, 0, 0], [0, 0, 255], [0, 255, 0]]
            .map(|fill| Dxf {
                fill: Some(fill),
                ..Default::default()
            })
            .to_vec();
        cf.blocks = match case {
            "interleaved" => vec![
                block(0, 0, 1),
                block(1, 1, 2),
                block(0, 2, 3),
                block(3, 1, 4),
            ],
            "adjacent" => vec![
                block(0, 0, 1),
                block(1, 1, 2),
                block(3, 1, 3),
                block(0, 2, 4),
            ],
            _ => unreachable!(),
        };
        a.dialogs.cell_sheet.cf_mgr = true;
        set_cf_manager_selected(&ctx, sid, Some((0, 0)));
        let render = |a: &mut SheetApp, events: Vec<E>| {
            ctx.run(
                egui::RawInput {
                    events,
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1440., 900.),
                    )),
                    ..Default::default()
                },
                |ctx| a.cf_manager(ctx),
            )
        };
        let click = |a: &mut SheetApp, label: &str| {
            let out = render(a, vec![]);
            let btn = out
                .platform_output
                .accesskit_update
                .as_ref()
                .unwrap()
                .nodes
                .iter()
                .find(|(_, n)| n.role() == Role::Button && n.label() == Some(label));
            let Some(b) = btn.and_then(|(_, n)| n.bounds()) else {
                panic!("missing button {label}")
            };
            let pos = egui::pos2(((b.x0 + b.x1) / 2.) as f32, ((b.y0 + b.y1) / 2.) as f32);
            let _ = render(a, vec![E::PointerMoved(pos)]);
            for pressed in [true, false] {
                let _ = render(
                    a,
                    vec![
                        E::PointerMoved(pos),
                        E::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: M::NONE,
                        },
                    ],
                );
            }
        };
        for _ in 0..10 {
            let _ = render(&mut a, vec![]);
        }
        let before = read(&a.wb);
        click(&mut a, "下移");
        let after = read(&a.wb);
        assert_ne!(before.0, after.0);
        assert_eq!(
            after.1,
            Some([255, 0, 0]),
            "case={case} groups={:?}",
            after.0
        );
        let path = env.path(&format!("{case}.xlsx"));
        sheetcore::xlsx::save_atomic(&path, &a.wb).unwrap();
        assert_eq!(read(&sheetcore::xlsx::load(&path).unwrap()), after);
        a.do_undo(false);
        assert_eq!(read(&a.wb), before);
        a.do_undo(true);
        assert_eq!(read(&a.wb), after);
    }
}
