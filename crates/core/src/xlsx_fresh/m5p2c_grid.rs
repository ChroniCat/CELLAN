#![cfg(test)]

use super::*;
use crate::{textbox::TextBox, xlsx};

#[test]
fn m5p2c_1455_drawing_bounds_and_cell_anchors_survive_fresh_and_delta_saves() {
    let dir = tempfile::tempdir().unwrap();
    for height in [18., 20., 27.] {
        let path = dir.path().join(format!("{height}.xlsx"));
        let mut book = Workbook::new_blank();
        let s = book.sheet_mut(0);
        s.rows.set_default(height);
        s.rows.set(4, 42.);
        let mut shape = TextBox {
            text: "Cost".into(),
            ..Default::default()
        };
        shape.set_rect_px(&s.cols, &s.rows, 65., 60., 160., 150.);
        let bounds = shape.rect_px(&s.cols, &s.rows);
        let anchors = (shape.from, shape.to);
        s.textboxes.push(shape);
        s.textboxes_dirty = true;
        for step in 0..2 {
            let receipt = xlsx::save_atomic_with_receipt(&path, &book).unwrap();
            receipt.adopt_document(&mut book, &path, true);
            let reopened = xlsx::load(&path).unwrap();
            for saved in [&book, &reopened] {
                let sh = saved.sheet(0);
                let tb = &sh.textboxes[0];
                assert_eq!((tb.from, tb.to), anchors);
                assert_eq!(sh.rows.size(4), 42.);
                assert_eq!(tb.rect_px(&sh.cols, &sh.rows), bounds);
                assert_eq!(sh.rows.default_size(), height);
                assert_eq!(tb.text, if step == 0 { "Cost" } else { "Total" });
            }
            let sh = book.sheet_mut(0);
            sh.textboxes[0].text = "Total".into();
            sh.textboxes_dirty = true;
            book.dirty = true;
        }
    }
}

#[test]
fn m5p2c_1455_new_shape_tab_keeps_width_height_and_untouched_neighbors() {
    let dir = tempfile::tempdir().unwrap();
    let original = dir.path().join("plain.xlsx");
    let output = dir.path().join("shapes.xlsx");
    xlsx::save_atomic(&original, &Workbook::new_blank()).unwrap();
    let mut book = xlsx::load(&original).unwrap();
    let original_grid = book.sheet(0).rows.default_size();
    let mut tab = Workbook::new_blank().sheets.remove(0);
    tab.name = "Objects".into();
    tab.cols.set_default(125.);
    let mut shape = TextBox {
        text: "Margin".into(),
        ..Default::default()
    };
    shape.set_rect_px(&tab.cols, &tab.rows, 125., 18., 250., 54.);
    let anchors = (shape.from, shape.to);
    tab.textboxes.push(shape);
    tab.textboxes_dirty = true;
    tab.layout_dirty = true;
    book.sheets.push(tab);
    book.dirty = true;
    xlsx::save_atomic(&output, &book).unwrap();
    let reopened = xlsx::load(&output).unwrap();
    assert_eq!(reopened.sheet(0).rows.default_size(), original_grid);
    let sh = reopened.sheet(1);
    let shape = &sh.textboxes[0];
    assert_eq!(sh.cols.default_size(), 125.);
    assert_eq!(sh.rows.default_size(), 18.);
    assert_eq!((shape.from, shape.to), anchors);
    assert_eq!(shape.rect_px(&sh.cols, &sh.rows), (125., 18., 250., 54.));
}

#[test]
fn m5p2c_1455_rotated_photo_and_textbox_share_one_grid() {
    use base64::Engine;
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.xlsx");
    let mut book = Workbook::new_blank();
    let sh = book.sheet_mut(0);
    let mut text = TextBox {
        text: "Costs".into(),
        ..Default::default()
    };
    text.set_rect_px(&sh.cols, &sh.rows, 50., 60., 160., 150.);
    let original = (text.from, text.to);
    sh.textboxes.push(text);
    sh.textboxes_dirty = true;
    let png = Arc::new(base64::engine::general_purpose::STANDARD.decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVQI12P4z8AAAAMBAQAY3Y2wAAAAAElFTkSuQmCC"
    ).unwrap());
    let photo = crate::pic::Picture {
        rect: (11, 3, 12, 5),
        off: [0, 0, 120_000, 120_000],
        rot_deg: 90.,
        part: crate::pic_write::memory_part(&png, "png"),
        data: Some(png),
        ext: "png".into(),
        name: "Costs".into(),
        ..Default::default()
    };
    let cells = photo.shown_cells(sh);
    let bounds = photo.bounds_px(&sh.cols, &sh.rows);
    sh.pictures.push(photo);
    sh.pictures_dirty = true;
    xlsx::save_atomic(&path, &book).unwrap();
    let loaded = xlsx::load(&path).unwrap();
    let s = loaded.sheet(0);
    let tb = &s.textboxes[0];
    assert_eq!((tb.from, tb.to), original);
    assert_eq!(tb.rect_px(&s.cols, &s.rows), (50., 60., 160., 150.));
    let pic = &s.pictures[0];
    assert_eq!(pic.shown_cells(s), cells);
    assert_eq!(pic.bounds_px(&s.cols, &s.rows), bounds);
}
