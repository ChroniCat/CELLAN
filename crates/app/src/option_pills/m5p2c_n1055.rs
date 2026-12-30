#![cfg(test)]
use super::*;

#[test]
fn m5p2c_1055_single_line_pill_overflow_count_inside_cell() {
    let _env = crate::test_env::TestEnv::new("qcpivui-badge");
    let ctx = egui::Context::default();
    crate::install_fonts(&ctx);
    let _ = ctx.run(Default::default(), |ctx| {
        egui::CentralPanel::default().show(ctx, |ui| {
            let dv = sheetcore::dv::DataValidation {
                ranges: vec![(0, 0, 0, 0)],
                kind: sheetcore::dv::DvKind::List,
                f1: "\"跨部门财务报表长期审核状态,待评审\"".into(),
                multi_select: true,
                pill_style: true,
                ..Default::default()
            };
            for size in [14., 16.] {
                for pad in [3., 4.] {
                    for width in (70..=130).chain([40, 50, 360]) {
                        let w = width as f32;
                        let pills = crate::option_pills::layout_cell_pills(
                            ui.painter(),
                            &dv,
                            "跨部门财务报表长期审核状态; 待评审",
                            w,
                            26.,
                            pad,
                            pad,
                            size,
                            0,
                            0,
                            false,
                            crate::theme::palette(),
                        );
                        if width < 70 {
                            let badge = pills.last().unwrap();
                            assert!(badge.galley.text().starts_with('+'));
                            assert!(
                                badge.offset.x + badge.text_offset.x + badge.galley.size().x
                                    <= w - pad + 0.1
                            );
                            continue;
                        }
                        assert_eq!(pills.len(), 2);
                        let p = &pills[1];
                        if width == 360 {
                            assert_eq!(p.galley.text(), "待评审");
                        } else {
                            assert_eq!(p.galley.text(), "+1");
                        }
                        assert!(p.offset.x >= pills[0].offset.x + pills[0].size.x);
                        assert!(
                            p.offset.x + p.text_offset.x + p.galley.size().x <= w - pad + 0.1,
                            "{width} {size} {pad}"
                        );
                    }
                }
            }
        });
    });
}
