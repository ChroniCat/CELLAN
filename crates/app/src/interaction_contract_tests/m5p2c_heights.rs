#![cfg(test)]

use super::*;

#[test]
fn m5p2c_1476_empty_autofit_respects_local_and_standard_grids() {
    let mut fx = DirtyFinanceSheetFixture::new("autofit-height-defaults", 1.);
    for (sheet, expected) in [(Sheet::new_blank("Local"), 18.), (Sheet::new("Standard"), 20.)] {
        let index = fx.app.wb.sheets.len();
        fx.app.wb.sheets.push(sheet);
        fx.app.switch_sheet_view(index);
        let sh = &mut fx.app.wb.sheets[index];
        assert_eq!(sh.rows.default_size(), expected);
        sh.rows.set(2, 12.);
        sh.layout_dirty = true;
        fx.app.undo.clear();
        let _ = fx.settle(3);
        let at = fx.row_header_divider_pt(2, -2.);
        let _ = fx.double_click_pos(at, Modifiers::NONE);
        let _ = fx.settle(1);
        let rows = &fx.app.wb.sheet(index).rows;
        assert_eq!(rows.size(2), expected);
        assert_eq!(rows.custom_size_at(2), None);
        assert!(fx.app.apply_undo(false));
        assert_eq!(fx.app.wb.sheet(index).rows.size(2), 12.);
        assert!(fx.app.apply_undo(true));
        assert_eq!(fx.app.wb.sheet(index).rows.size(2), expected);
    }
}
