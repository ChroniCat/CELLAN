//! What a picture says and links to survives changes to how it looks.
#![cfg(test)]

use super::*;
use crate::pic::{Picture, PicturePlacement};
use std::sync::Arc;

const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0,
    0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84, 8, 215, 99, 248, 207, 192, 0, 0, 3, 1, 1,
    0, 24, 221, 141, 176, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
];
const DRAWING: &str = "xl/drawings/drawing1.xml";
const RELS: &str = "xl/drawings/_rels/drawing1.xml.rels";

fn part(path: &Path, name: &str) -> String {
    String::from_utf8(crate::fixups::read_part_file(path, name).unwrap()).unwrap()
}

/// A book with one picture that has a description and a link to `Data!A2`.
fn linked_picture(path: &Path, placement: PicturePlacement) {
    let mut wb = crate::model::Workbook::new_blank();
    wb.sheets[0].pictures.push(Picture {
        name: "合成图片".into(),
        rect: (10, 4, 14, 7),
        placement,
        part: memory_part(PNG, "png"),
        data: Some(Arc::new(PNG.to_vec())),
        ext: "png".into(),
        ..Picture::default()
    });
    wb.sheets[0].pictures_dirty = true;
    crate::xlsx::save(path, &wb).unwrap();
    let xml = part(path, DRAWING);
    let start = xml.find("<xdr:cNvPr ").unwrap();
    let end = start + xml[start..].find("/>").unwrap();
    let xml = format!(
        "{} descr=\"Maker Note\"><a:hlinkClick r:id=\"rIdLink\"/></xdr:cNvPr>{}",
        &xml[..end],
        &xml[end + 2..]
    );
    let rels = part(path, RELS).replace(
        "</Relationships>",
        "<Relationship Id=\"rIdLink\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"#Data!A2\"/></Relationships>",
    );
    roxmltree::Document::parse(&xml).unwrap();
    crate::fixups::write_parts(
        path,
        &[(DRAWING.into(), xml.into_bytes()), (RELS.into(), rels.into_bytes())],
    )
    .unwrap();
}

/// The description of the only picture and where its link leads, read from the saved parts.
fn note_and_target(path: &Path) -> (Option<String>, Option<String>) {
    let (xml, rels) = (part(path, DRAWING), part(path, RELS));
    let (xml, rels) =
        (roxmltree::Document::parse(&xml).unwrap(), roxmltree::Document::parse(&rels).unwrap());
    let mut props = xml.descendants().filter(|n| n.tag_name().name() == "cNvPr");
    let prop = props.next().unwrap();
    assert!(props.next().is_none(), "one picture stays one object");
    let id = prop
        .descendants()
        .find(|n| n.tag_name().name() == "hlinkClick")
        .and_then(|n| n.attributes().find(|a| a.name() == "id").map(|a| a.value().to_owned()));
    let target = id.and_then(|id| {
        rels.descendants()
            .find(|n| n.attribute("Id") == Some(id.as_str()))
            .and_then(|n| n.attribute("Target").map(str::to_owned))
    });
    (prop.attribute("descr").map(str::to_owned), target)
}

fn kept() -> (Option<String>, Option<String>) {
    (Some("Maker Note".into()), Some("#Data!A2".into()))
}

#[test]
fn m5p1_1391_cropping_and_turning_keep_the_description_and_the_link() {
    let dir = tempfile::tempdir().unwrap();
    type Edit = fn(&mut Picture);
    let edits: [(&str, Edit); 6] = [
        ("move", |p| p.rect = (14, 5, 18, 8)),
        ("crop", |p| p.crop = [0.1, 0.0, 0.0, 0.0]),
        ("turn", |p| p.rot_deg = 90.0),
        ("tilt", |p| p.rot_deg = 30.0),
        ("mirror", |p| p.flip_h = true),
        ("all", |p| {
            p.rect = (14, 5, 18, 8);
            p.crop = [0.1, 0.0, 0.2, 0.0];
            p.rot_deg = 90.0;
        }),
    ];
    let fixed = PicturePlacement::OneCell { width_emu: 960_000, height_emu: 480_000 };
    for (kind, placement) in [("cells", PicturePlacement::default()), ("fixed", fixed)] {
        let source = dir.path().join(format!("{kind}.xlsx"));
        linked_picture(&source, placement);
        for (name, edit) in edits {
            let mut wb = crate::xlsx::load(&source).unwrap();
            let before = wb.sheets[0].pictures[0].clone();
            edit(&mut wb.sheets[0].pictures[0]);
            let wanted = wb.sheets[0].pictures[0].clone();
            wb.sheets[0].pictures_dirty = true;
            wb.dirty = true;
            let out = dir.path().join(format!("{kind}-{name}.xlsx"));
            crate::xlsx::save(&out, &wb).unwrap();
            assert_eq!(note_and_target(&out), kept(), "{kind} {name}");

            let mut again = crate::xlsx::load(&out).unwrap();
            let shown = &again.sheets[0].pictures[0];
            assert!(PicLook::of(shown).same(PicLook::of(&wanted)), "{kind} {name}: {shown:?}");
            assert_eq!(
                (shown.rect.0, shown.rect.1),
                (wanted.rect.0, wanted.rect.1),
                "{kind} {name}: {shown:?}"
            );

            // Undone after the save, then saved once more.
            again.sheets[0].pictures[0] = Picture { part: shown.part.clone(), ..before.clone() };
            again.sheets[0].pictures_dirty = true;
            again.dirty = true;
            crate::xlsx::save(&out, &again).unwrap();
            assert_eq!(note_and_target(&out), kept(), "{kind} {name} undone");
            let undone = crate::xlsx::load(&out).unwrap();
            let shown = &undone.sheets[0].pictures[0];
            assert!(PicLook::of(shown).same(PicLook::of(&before)), "{kind} {name}: {shown:?}");
            assert_eq!(shown.rect, before.rect, "{kind} {name}");
        }
    }
}

#[test]
fn m5p1_1391_a_changed_picture_does_not_take_the_link_of_its_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("copies.xlsx");
    linked_picture(&path, PicturePlacement::default());
    let mut wb = crate::xlsx::load(&path).unwrap();
    // The copy is new and cropped, the linked original stays as it was.
    let copy = Picture {
        name: "副本".into(),
        rect: (10, 1, 14, 4),
        crop: [0.2, 0.0, 0.0, 0.0],
        ..wb.sheets[0].pictures[0].clone()
    };
    wb.sheets[0].pictures.insert(0, copy);
    wb.sheets[0].pictures_dirty = true;
    wb.dirty = true;
    crate::xlsx::save(&path, &wb).unwrap();
    let xml = part(&path, DRAWING);
    let doc = roxmltree::Document::parse(&xml).unwrap();
    let props: Vec<_> = doc
        .descendants()
        .filter(|n| n.tag_name().name() == "cNvPr")
        .map(|n| (n.attribute("name").unwrap(), n.attribute("descr"), n.has_children()))
        .collect();
    assert!(props.contains(&("合成图片", Some("Maker Note"), true)), "{props:?}");
    assert!(props.contains(&("副本", None, false)), "{props:?}");

    // Both saved objects share their pixels, but have different descriptions and targets.
    let copy = doc.descendants().find(|n| n.attribute("name") == Some("副本")).unwrap();
    let range = copy.range();
    assert!(xml[range.clone()].ends_with("/>"));
    let drawing = format!(
        "{} descr=\"Copy Note\"><a:hlinkClick r:id=\"rIdCopy\"/></xdr:cNvPr>{}",
        &xml[..range.end - 2],
        &xml[range.end..]
    );
    let links = part(&path, RELS).replace(
        "</Relationships>",
        "<Relationship Id=\"rIdCopy\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink\" Target=\"#Data!B3\"/></Relationships>",
    );
    crate::fixups::write_parts(
        &path,
        &[(DRAWING.into(), drawing.into_bytes()), (RELS.into(), links.into_bytes())],
    ).unwrap();
    for (reverse, crop) in [(false, true), (true, true), (false, false), (true, false)] {
        let mut wb = crate::xlsx::load(&path).unwrap();
        let pictures = &mut wb.sheets[0].pictures;
        assert_eq!(pictures.len(), 2);
        assert_eq!(pictures[0].part, pictures[1].part);
        if reverse {
            pictures.reverse();
        }
        let first = pictures[0].rect;
        pictures[0].rect = pictures[1].rect;
        pictures[1].rect = first;
        if crop {
            for picture in pictures.iter_mut() {
                picture.crop[0] = if picture.name == "副本" { 0.30 } else { 0.15 };
            }
        }
        let wanted = pictures.clone();
        wb.sheets[0].pictures_dirty = true;
        wb.dirty = true;
        let out = dir.path().join(format!("swapped-{reverse}-{crop}.xlsx"));
        crate::xlsx::save(&out, &wb).unwrap();
        let back = crate::xlsx::load(&out).unwrap();
        let (xml, rels) = (part(&out, DRAWING), part(&out, RELS));
        let drawing = roxmltree::Document::parse(&xml).unwrap();
        let links = roxmltree::Document::parse(&rels).unwrap();
        for expected in &wanted {
            let name = expected.name.as_str();
            let shown = back.sheets[0].pictures.iter().find(|p| p.name == name).unwrap();
            assert_eq!(shown.rect, expected.rect, "{name}");
            assert!(PicLook::of(shown).same(PicLook::of(expected)), "{name}");
            let prop = drawing.descendants().find(|n| n.attribute("name") == Some(name)).unwrap();
            let link = prop.descendants().find(|n| n.tag_name().name() == "hlinkClick").unwrap();
            let rid = link.attributes().find(|a| a.name() == "id").unwrap().value();
            let rel = links.descendants().find(|n| n.attribute("Id") == Some(rid)).unwrap();
            let pair = if name == "副本" { ("Copy Note", "#Data!B3") } else { ("Maker Note", "#Data!A2") };
            assert_eq!((prop.attribute("descr"), rel.attribute("Target")), (Some(pair.0), Some(pair.1)));
        }
    }
}

#[test]
fn m5p1_1391_pictures_without_a_transform_keep_their_description_and_link() {
    let dir = tempfile::tempdir().unwrap();
    for empty in [false, true] {
        let path = dir.path().join("optional-transform.xlsx");
        linked_picture(&path, PicturePlacement::default());
        let mut xml = part(&path, DRAWING);
        let start = xml.find("<a:xfrm").unwrap();
        let end = xml.find("</a:xfrm>").unwrap() + "</a:xfrm>".len();
        xml.replace_range(start..end, if empty { "<a:xfrm/>" } else { "" });
        crate::fixups::write_parts(&path, &[(DRAWING.into(), xml.into_bytes())]).unwrap();
        let mut wb = crate::xlsx::load(&path).unwrap();
        let sheet = &mut wb.sheets[0];
        sheet.pictures[0].crop = [0.1, 0.0, 0.0, 0.0];
        sheet.pictures[0].rot_deg = 30.0;
        sheet.pictures_dirty = true;
        wb.dirty = true;
        crate::xlsx::save(&path, &wb).unwrap();
        assert_eq!(note_and_target(&path), kept(), "empty xfrm: {empty}");
        let back = crate::xlsx::load(&path).unwrap();
        assert!(PicLook::of(&back.sheets[0].pictures[0]).same(PicLook::of(&wb.sheets[0].pictures[0])));
    }
}
