#![cfg(test)]
use super::*;

#[test]
fn m5p2d_64_column_percentage_and_row_italic_compose_in_either_order() {
    let env = crate::test_env::TestEnv::new("axis-row-column");
    for col_first in [true, false] {
        let mut a = app();
        a.wb.sheet_mut(0).set(5, 2, number(0.25));
        for col in [col_first, !col_first] {
            if col {
                a.sel = (0, 2);
                a.sel_end = (1048575, 2);
                a.apply_style(|s| {
                    s.bold = true;
                    s.format = "0%".into();
                });
            } else {
                a.sel = (5, 0);
                a.sel_end = (5, 16383);
                a.apply_style(|s| s.italic = true);
            }
        }
        let check = |w: &Workbook| {
            let style = |r, c| w.styles.get(w.sheet(0).style_of(r, c));
            assert!(style(5, 2).bold && style(5, 2).italic);
            assert_eq!(style(5, 2).format, "0%");
            assert_eq!(w.display_cell(0, 5, 2), "25%");
            assert!(style(6, 2).bold && !style(6, 2).italic);
            assert!(style(5, 3).italic && !style(5, 3).bold);
        };
        check(&a.wb);
        let p = env.path(&format!("axis-{col_first}.xlsx"));
        sheetcore::xlsx::save_atomic(&p, &a.wb).unwrap();
        check(&sheetcore::xlsx::load(&p).unwrap());
        a.do_undo(false);
        assert!(a.wb.sheet(0).explicit_style_of(5, 2).is_none());
        a.do_undo(true);
        check(&a.wb);
    }
}
