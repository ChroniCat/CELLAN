#![cfg(test)]
use super::*;

#[test]
fn m5p2d_982_single_cell_go_to_rules_uses_complete_rule_rectangles() {
    use crate::wps_menus::SpecialTarget as T;
    let _env = crate::test_env::TestEnv::new("m5p2d-982");
    for rect in [
        (2999, 0, 2999, 0),
        (1, 0, 4999, 0),
        (0, 201, 0, 201),
        (0, 16000, 1, 16383),
    ] {
        for cf in [false, true] {
            let mut a = app();
            if cf {
                a.wb.sheets[0].cf.blocks.push(sheetcore::cf::CfBlock {
                    ranges: vec![rect],
                    rules: vec![sheetcore::cf::CfRule {
                        priority: 1,
                        stop: false,
                        kind: sheetcore::cf::CfKind::CellIs {
                            op: sheetcore::cf::CfOp::Greater,
                            a: "10".into(),
                            b: String::new(),
                            dxf: 0,
                        },
                    }],
                    pivot: false,
                });
            } else {
                a.wb.sheets[0].dv.push(sheetcore::dv::DataValidation {
                    ranges: vec![rect],
                    kind: sheetcore::dv::DvKind::Whole,
                    f1: "1".into(),
                    f2: "10".into(),
                    ..Default::default()
                });
            }

            a.sel = (0, 0);
            a.sel_end = a.sel;
            a.select_special(if cf {
                T::CondFormats
            } else {
                T::DataValidation
            });
            assert_eq!(a.sel_rects(), vec![rect], "cf={cf} {}", a.status);
        }
    }
}
