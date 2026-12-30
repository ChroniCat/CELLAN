#![cfg(test)]
use super::*;
use sheetcore::{Cell, Value};
fn open(ctx: &eframe::egui::Context) -> Box<crate::SheetApp> {
    let mut a = crate::SheetApp::new_with_context(ctx, None);
    a.workspace.has_open_workbook = true;
    a.workspace.show_start = false;
    a.app.autosave = false;
    a.doc.collab.auto_share = false;
    a
}
#[test]
fn m5p2b_s_1266_preview_retains_axis_spans_instead_of_the_cartesian_product() {
    let env = crate::test_env::TestEnv::new("s-view-preview");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    for (rows, cols) in [(2000, 200), (5000, 500), (100_000, 1200)] {
        let mut a = open(&ctx);
        let s = a.wb.sheet_mut(0);
        for (r, c, n) in [(0, 0, 1.), (rows - 1, cols - 1, 2.)] {
            s.set(
                r,
                c,
                Cell {
                    value: Value::Number(n),
                    formula: None,
                },
            );
        }
        s.page.scale = 400;
        s.page.fit_to_page = false;
        for over in [false, true] {
            for grid in [false, true] {
                let s = a.wb.sheet_mut(0);
                s.page.gridlines = grid;
                s.page.page_order_over_then_down = over;
                let (_, setup) = a.current_studio_effective_setup();
                let (first, ops, total) = a.cached_preview_layout_and_ops(&setup, 0);
                let (last, last_ops, same) = a.cached_preview_layout_and_ops(&setup, total - 1);
                assert!(std::sync::Arc::ptr_eq(&first, &last));
                assert_eq!(same, total);
                assert!(!ops.texts.is_empty() && !last_ops.texts.is_empty());
                if grid {
                    assert!(total > 4096);
                    assert_eq!(first.body_page(0).unwrap().rows.0, 0);
                    let tail = first.body_page(total - 1).unwrap();
                    assert_eq!((tail.rows.1, tail.cols.1), (rows - 1, cols - 1));
                    let (middle, ops, same) = a.cached_preview_layout_and_ops(&setup, total / 2);
                    assert_eq!(total, same);
                    assert!(std::sync::Arc::ptr_eq(&first, &middle));
                    assert!(!ops.lines.is_empty());
                    eprintln!(
                        "over={over}, pages={total}, retained={} bytes",
                        first.span_storage_bytes()
                    );
                    assert!(first.span_storage_bytes() * 8 < total * 16);
                    assert!(
                        first.pages.capacity() < total / 2,
                        "materialized {} slots for {total} pages",
                        first.pages.capacity()
                    );
                } else {
                    assert_eq!(total, 2);
                }
            }
        }
    }
}

#[test]
fn m5p2b_s_1267_one_printed_cell_does_not_generate_off_page_pattern_points() {
    use sheetcore::{style::CellStyle, style_ext::SimpleFillPattern};
    let env = crate::test_env::TestEnv::new("s-view-print-pattern");
    env.sc("SC_AUTO_SHARE", "0");
    let ctx = eframe::egui::Context::default();
    let mut a = open(&ctx);
    let pat = SimpleFillPattern {
        kind: SimpleFillPattern::from_ooxml_name("darkGray"),
        fg: [55; 3],
    };
    let sid = a.wb.styles.intern_derived(
        0,
        CellStyle {
            fill_pattern: Some(pat),
            ..Default::default()
        },
    );
    let s = a.wb.sheet_mut(0);
    s.set(
        0,
        0,
        Cell {
            value: Value::Number(1.),
            formula: None,
        },
    );
    s.merges.merge_range(0, 0, 99, 9);
    s.set_style(0, 0, sid);
    s.page.print_area = Some((0, 0, 0, 0));
    for bw in [true, false] {
        a.wb.sheet_mut(0).page.black_and_white = bw;
        let (_, setup) = a.current_studio_effective_setup();
        let (layout, ops, total) = a.cached_preview_layout_and_ops(&setup, 0);
        assert_eq!(total, 1);
        let dots = ops
            .rects
            .iter()
            .filter(|r| r.4 == [55; 3])
            .collect::<Vec<_>>();
        if bw {
            assert!(dots.is_empty());
            continue;
        }
        assert!(!dots.is_empty());
        let (w, h) = layout.page_size;
        let off = dots
            .iter()
            .filter(|r| r.0 > w || r.1 > h || r.0 + r.2 < 0. || r.1 + r.3 < 0.)
            .count();
        eprintln!("pattern dots={}, offscreen={off}", dots.len());
        assert_eq!(
            off,
            0,
            "pattern marks outside the paper, total {}",
            dots.len()
        );
    }
}
