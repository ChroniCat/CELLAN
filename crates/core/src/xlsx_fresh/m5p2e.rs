#![cfg(test)]

use super::*;
use crate::xlsx;

#[test]
fn m5p2e_1476_appended_grid_survives_delta_and_structural_writes() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base.xlsx");
    xlsx::save_atomic(&base, &Workbook::new_blank()).unwrap();
    for structural in [false, true] {
        for populated in [false, true] {
            for height in [20., 27., 18.] {
                let mut book = xlsx::load(&base).unwrap();
                let mut sheet = if height == 18. {
                    Sheet::new_blank("Appended")
                } else {
                    Sheet::new("Appended")
                };
                if height == 27. {
                    sheet.rows.set_default(height);
                }
                if populated {
                    sheet.set(
                        51,
                        0,
                        Cell {
                            value: Value::Number(52.),
                            formula: None,
                        },
                    );
                }
                if structural {
                    sheet.rows.set(7, 31.);
                    sheet.cols.set_default(125.);
                    sheet.layout_dirty = true;
                }
                let before = sheet.rows.pos(51);
                book.sheets.push(sheet);
                book.dirty = true;
                let path = dir
                    .path()
                    .join(format!("{structural}-{populated}-{height}.xlsx"));
                let receipt = xlsx::save_atomic_with_receipt(&path, &book).unwrap();
                receipt.adopt_document(&mut book, &path, true);
                let back = xlsx::load(&path).unwrap();
                for check in [&book, &back] {
                    let s = check.sheet(1);
                    assert_eq!(
                        s.rows.default_size(),
                        height,
                        "structural={structural}, populated={populated}"
                    );
                    assert_eq!(s.rows.pos(51), before);
                    if structural {
                        assert_eq!(s.cols.default_size(), 125.);
                        assert_eq!(s.rows.size(7), 31.);
                    }
                    if populated {
                        assert_eq!(s.value(51, 0), Value::Number(52.));
                    }
                }
            }
        }
    }
}

#[test]
fn m5p2e_1476_saved_blank_then_drawing_and_whole_axis_reset_use_the_same_grid() {
    use crate::{sync::MAX_ROWS, textbox::TextBox};
    let dir = tempfile::tempdir().unwrap();
    for height in [18., 20., 27.] {
        let mut book = Workbook::new_blank();
        let path = dir.path().join(format!("axis-{height}.xlsx"));
        if height != 18. {
            book.sheet_mut(0).rows.set_default(height);
        }
        let save = |book: &mut Workbook| {
            let receipt = xlsx::save_atomic_with_receipt(&path, book).unwrap();
            receipt.adopt_document(book, &path, true);
            let xml = String::from_utf8(
                crate::patch::stage_read_part(&path, "xl/worksheets/sheet1.xml").unwrap(),
            )
            .unwrap();
            assert!(xml.matches("<row ").count() <= 3);
            xlsx::load(&path).unwrap()
        };
        let first = save(&mut book);
        assert_eq!(first.sheet(0).rows.default_size(), height);
        let sheet = book.sheet_mut(0);
        let mut shape = TextBox {
            text: "Net".into(),
            ..Default::default()
        };
        shape.set_rect_px(&sheet.cols, &sheet.rows, 65., 60., 160., 150.);
        let anchors = (shape.from, shape.to);
        sheet.textboxes.push(shape);
        sheet.textboxes_dirty = true;
        book.dirty = true;
        let inserted = save(&mut book);
        let check = |b: &Workbook| {
            let sheet = b.sheet(0);
            let object = &sheet.textboxes[0];
            assert_eq!((object.from, object.to), anchors);
            assert_eq!(
                object.rect_px(&sheet.cols, &sheet.rows),
                (65., 60., 160., 150.)
            );
            assert_eq!(sheet.rows.size(MAX_ROWS - 1), height);
        };
        check(&inserted);
        for size in [Some(40.), None] {
            let sheet = book.sheet_mut(0);
            sheet.rows.set_runs(&[(0, MAX_ROWS - 1, size)]);
            sheet.layout_dirty = true;
            book.dirty = true;
            let again = save(&mut book);
            if let Some(h) = size {
                assert_eq!(again.sheet(0).rows.size(MAX_ROWS - 1), h);
            } else {
                check(&again);
            }
        }
    }
}
