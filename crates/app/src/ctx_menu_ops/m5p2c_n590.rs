#![cfg(test)]
use super::*;

#[test]
fn m5p2c_590_locked_filter_parent_follows_permitted_children() {
    use crate::test_env::{FixtureSheets as _, TestEnv};
    let _env = TestEnv::new("filter-parent");
    for (filter, sort) in [(true, false), (false, true), (false, false), (true, true)] {
        for existing in [true, false] {
            let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
            let mut p = sheetcore::protection::SheetProtection::default();
            p.perms.auto_filter = filter;
            p.perms.sort = sort;
            let sh = a.wb.fixture_sheet_mut(0);
            sh.protection = Some(p);
            if existing {
                use sheetcore::sort_filter::{CmpOp, Criterion, Filter};
                let mut f = Filter::new(0, 0, 3, 1);
                f.criteria.insert(1, Criterion::new(CmpOp::Gt, "15"));
                sh.filter = Some(f);
            }
            let rows = a.cell_ctx_menu_rows();
            for (action, allow) in [(CtxAct::FilterByCellValue, filter), (CtxAct::SortAsc, sort)] {
                let (i, parent) = rows
                    .iter()
                    .enumerate()
                    .find(|(_, r)| r.children.iter().any(|k| k.act == Some(action)))
                    .unwrap();
                let leaf = parent
                    .children
                    .iter()
                    .find(|k| k.act == Some(action))
                    .unwrap();
                assert_eq!(leaf.enabled, allow);
                assert_eq!(parent.enabled, allow);
                assert_eq!(ctx_row_focusable(&rows, i), allow);
                if existing && action == CtxAct::FilterByCellValue {
                    let clear = parent
                        .children
                        .iter()
                        .find(|k| k.act == Some(CtxAct::ClearFilter))
                        .unwrap();
                    assert_eq!(clear.enabled, filter);
                }
            }
            assert!(
                !rows
                    .iter()
                    .find(|r| r.act == Some(CtxAct::ClearContents))
                    .unwrap()
                    .enabled
            );
            assert_eq!(a.undo.depth(), (0, 0));
        }
    }
}
