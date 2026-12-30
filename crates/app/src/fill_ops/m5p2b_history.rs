#![cfg(test)]
use super::*;

thread_local! { static CHECK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }
pub(super) fn reject_dense_axis(
    sh: &sheetcore::Sheet,
    rects: &[(u32, u32, u32, u32)],
    skip_whole_axis_styles: bool,
) {
    if CHECK.with(|v| v.get()) {
        for &rect in rects {
            if is_full_col_rect(rect) && sh.col_styles.intersects_range(rect.1, rect.3) {
                assert!(
                    skip_whole_axis_styles,
                    "grouped clear would expand inherited column style"
                );
            }
        }
    }
}

#[test]
fn m5p2b_491_grouped_clear_keeps_empty_axis_formats_sparse_with_one_undo() {
    let _env = crate::test_env::TestEnv::new("clear-grouped-formats");
    let mut a = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    a.wb.sheets.push(sheetcore::Sheet::new("Other"));
    a.interaction.selected_sheets.extend([0, 1]);
    let sid = a.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    for sh in &mut a.wb.sheets {
        sh.set_col_style(0, sid);
        sh.set_col_style(1, sid);
        assert_eq!(sh.len(), 0);
        let policy = CellTransferPolicy::for_op(TransferOpKind::ClearFormats);
        let area = [(0, 0, sheetcore::sync::MAX_ROWS - 1, 0)];
        let count = count_styled_cells_in_rect_bounded(sh, area[0], usize::MAX, false).unwrap();
        assert_eq!(count, sheetcore::sync::MAX_ROWS as usize);
        assert!(
            collect_clear_keys_for_sheet(sh, &area, policy, Some(64), true)
                .unwrap()
                .is_empty()
        );
    }
    a.sel = (0, 0);
    a.sel_end = (sheetcore::sync::MAX_ROWS - 1, 0);
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            CHECK.with(|v| v.set(false));
        }
    }
    let _reset = Reset;
    CHECK.with(|v| v.set(true));
    a.clear_formats();
    assert_eq!(a.undo.depth(), (1, 0));
    let retained = a.undo.total_payload_bytes();
    eprintln!("inherited=2097152 grouped history bytes={retained}");
    assert!(retained > 0 && retained < 64 * 1024);
    for sh in &a.wb.sheets {
        assert_eq!(sh.style_of(sheetcore::sync::MAX_ROWS - 1, 0), 0);
        assert_eq!(sh.style_of(0, 1), sid);
        assert!(sh.styles.is_empty());
    }
    let before_no_op = a.doc_gen;
    a.clear_formats();
    assert_eq!(a.doc_gen, before_no_op);
    assert_eq!(a.undo.depth(), (1, 0));
    a.do_undo(false);
    for sh in &a.wb.sheets {
        assert_eq!(sh.style_of(55555, 0), sid);
    }
    a.do_undo(true);
    for sh in &a.wb.sheets {
        assert_eq!(sh.style_of(55555, 0), 0);
    }
}

#[test]
fn m5p2b_491_grouped_whole_rows_clear_inputs_respects_protection_and_filtering() {
    let _env = crate::test_env::TestEnv::new("grouped-rows-history");
    let mut app = crate::SheetApp::new_with_context(&eframe::egui::Context::default(), None);
    app.wb.sheets.push(sheetcore::Sheet::new("Other"));
    app.interaction.selected_sheets.extend([0, 1]);
    app.sel = (3, 0);
    app.sel_end = (4, sheetcore::sync::MAX_COLS - 1);
    let sid = app.wb.styles.intern(sheetcore::style::CellStyle {
        bold: true,
        ..Default::default()
    });
    for sh in &mut app.wb.sheets {
        sh.set_row_style_range(3, 4, sid);
        for r in 3..=4 {
            sh.set(
                r,
                0,
                sheetcore::Cell {
                    value: sheetcore::Value::Number(r as f64),
                    formula: None,
                },
            );
        }
    }
    app.wb.sheet_mut(1).hidden_rows.insert(4);
    app.wb.sheet_mut(1).protection = Some(Default::default());
    let start = app.doc_gen;
    app.clear_all();
    assert_eq!(app.undo.depth(), (0, 0));
    assert_eq!(app.doc_gen, start);
    assert_eq!(app.wb.sheet(0).style_of(3, 20), sid);
    assert_eq!(app.wb.sheet(0).value(3, 0), sheetcore::Value::Number(3.));
    app.wb.sheet_mut(1).protection = None;
    app.clear_all();
    assert_eq!(app.undo.depth(), (1, 0), "{}", app.status);
    let check = |app: &crate::SheetApp, cleared: bool| {
        for si in 0..=1 {
            for row in 3..=4 {
                let removed = cleared && (si == 0 || row == 3);
                assert_eq!(
                    app.wb.sheet(si).style_of(row, 120),
                    if removed { 0 } else { sid }
                );
                assert_eq!(
                    app.wb.sheet(si).value(row, 0),
                    if removed {
                        sheetcore::Value::Empty
                    } else {
                        sheetcore::Value::Number(row as f64)
                    }
                );
            }
        }
    };
    check(&app, true);
    app.do_undo(false);
    check(&app, false);
    app.do_undo(true);
    check(&app, true);
}
