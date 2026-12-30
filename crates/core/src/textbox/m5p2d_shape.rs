#![cfg(test)]

use super::{ShapeKind, TextBox, new_drawing_xml};
use crate::{Workbook, xlsx};
use std::{io::Read, path::Path};

const PART: &str = "xl/drawings/drawing1.xml";
fn shape(text: &str) -> TextBox {
    TextBox {
        id: 2,
        name: "Budget".into(),
        kind: ShapeKind::Rect,
        text: text.into(),
        from: (0, 0, 2, 0),
        to: (3, 0, 6, 0),
        ..Default::default()
    }
}
fn fresh(t: TextBox) -> Workbook {
    let mut w = Workbook::new_blank();
    w.sheet_mut(0).textboxes.push(t);
    w.sheet_mut(0).textboxes_dirty = true;
    w
}
fn source(file: &Path, xml: &str) -> Workbook {
    xlsx::save_atomic(file, &fresh(shape("old"))).unwrap();
    roxmltree::Document::parse(xml).unwrap();
    crate::fixups::write_parts(file, &[(PART.to_owned(), xml.as_bytes().to_vec())]).unwrap();
    xlsx::load(file).unwrap()
}
fn save(w: &mut Workbook, file: &Path) -> (Workbook, String) {
    w.dirty = true;
    w.sheet_mut(0).textboxes_dirty = true;
    xlsx::save_atomic(file, w).unwrap();
    let mut zip = zip::ZipArchive::new(std::fs::File::open(file).unwrap()).unwrap();
    let mut xml = String::new();
    zip.by_name(PART).unwrap().read_to_string(&mut xml).unwrap();
    roxmltree::Document::parse(&xml).unwrap();
    (xlsx::load(file).unwrap(), xml)
}

#[test]
fn m5p2d_1287_alignment_reaches_every_paragraph_and_keeps_existing_runs() {
    for removed in [1, 2, 0] {
        let dir = tempfile::tempdir().unwrap();
        let seed = new_drawing_xml(&[shape("First\nSecond")]);
        let input = seed.replacen(r#"<a:pPr algn="l"/>"#, "", removed).replacen(
            "<a:rPr ",
            r#"<a:rPr i="1" "#,
            1,
        );
        assert_eq!(input.matches("<a:pPr").count(), 2 - removed);
        let mut w = source(&dir.path().join("input.xlsx"), &input);
        w.sheet_mut(0).textboxes[0].align = 1;
        let (back, xml) = save(&mut w, &dir.path().join("out.xlsx"));
        let doc = roxmltree::Document::parse(&xml).unwrap();
        let paras = doc
            .descendants()
            .filter(|n| n.has_tag_name("p"))
            .collect::<Vec<_>>();
        assert_eq!(paras.len(), 2);
        for p in &paras {
            let props = p
                .children()
                .filter(|n| n.has_tag_name("pPr"))
                .collect::<Vec<_>>();
            assert_eq!(props.len(), 1);
            assert_eq!(props[0].attribute("algn"), Some("ctr"));
        }
        assert!(
            paras[0]
                .descendants()
                .any(|n| n.has_tag_name("rPr") && n.attribute("i") == Some("1"))
        );
        assert_eq!(back.sheet(0).textboxes[0].text, "First\nSecond");
    }
}

#[test]
fn m5p2d_1289_aspect_lock_survives_creation_toggle_and_foreign_lock_properties() {
    let dir = tempfile::tempdir().unwrap();
    let mut tb = shape("Budget");
    tb.lock_aspect = true;
    let mut w = fresh(tb);
    let (mut back, xml) = save(&mut w, &dir.path().join("new.xlsx"));
    assert!(back.sheet(0).textboxes[0].lock_aspect);
    assert!(xml.contains(r#"noChangeAspect="1""#));
    let existing = xml.replace(
        r#"noChangeAspect="1""#,
        r#"noChangeAspect="true" noRot="1""#,
    );
    back = source(&dir.path().join("foreign.xlsx"), &existing);
    assert!(back.sheet(0).textboxes[0].lock_aspect);
    for (i, locked) in [false, true].into_iter().enumerate() {
        back.sheet_mut(0).textboxes[0].lock_aspect = locked;
        let (next, xml) = save(&mut back, &dir.path().join(format!("toggle-{i}.xlsx")));
        assert_eq!(next.sheet(0).textboxes[0].lock_aspect, locked);
        assert!(xml.contains(r#"noRot="1""#));
        back = next;
    }
}

#[test]
fn m5p2d_1292_empty_shape_style_persists_before_and_after_first_input() {
    for (size, sz, color, input) in [
        (18., "1800", [0, 0, 255], "X"),
        (24., "2400", [26, 60, 94], "First"),
    ] {
        for start in [None, Some(""), Some("Title")] {
            let dir = tempfile::tempdir().unwrap();
            let mut w = if let Some(t) = start {
                let seed = new_drawing_xml(&[shape(t)]);
                source(&dir.path().join("seed.xlsx"), &seed)
            } else {
                fresh(shape(""))
            };
            let tb = &mut w.sheet_mut(0).textboxes[0];
            tb.text.clear();
            tb.bold = true;
            tb.size = size;
            tb.color = color;
            let (mut back, xml) = save(&mut w, &dir.path().join("empty.xlsx"));
            let doc = roxmltree::Document::parse(&xml).unwrap();
            assert!(
                doc.descendants()
                    .any(|n| n.has_tag_name("endParaRPr") && n.attribute("sz") == Some(sz))
            );
            let verify = |w: &Workbook, text: &str| {
                let t = &w.sheet(0).textboxes[0];
                assert_eq!(t.text, text);
                assert_eq!((t.bold, t.size, t.color), (true, size, color));
            };
            verify(&back, "");
            back.sheet_mut(0).textboxes[0].text = input.into();
            let (after, _) = save(&mut back, &dir.path().join("entered.xlsx"));
            verify(&after, input);
        }
    }
}
