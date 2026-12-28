//! UI-20：图片进内存模型、统一保存、重复保存不增生、未保存不改文件。

use std::io::Read;
use std::path::PathBuf;

fn temp_path(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("sc_ui20_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// 1×1 透明 PNG（67 字节）
fn tiny_png() -> Vec<u8> {
    const B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
    b64_decode(B64)
}

fn b64_decode(s: &str) -> Vec<u8> {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u32;
    for ch in s.bytes() {
        if ch == b'=' {
            break;
        }
        let Some(pos) = T.iter().position(|c| *c == ch) else { continue };
        buf = (buf << 6) | pos as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    out
}

fn part(path: &std::path::Path, name: &str) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let mut zip = zip::ZipArchive::new(file).ok()?;
    let mut f = zip.by_name(name).ok()?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).ok()?;
    Some(buf)
}

fn names(path: &std::path::Path) -> Vec<String> {
    let file = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(file).unwrap();
    (0..zip.len()).map(|i| zip.by_index(i).unwrap().name().unwrap().into_owned()).collect()
}

fn base_book(path: &std::path::Path) {
    let mut wb = sheetcore::model::Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        sheetcore::model::Cell {
            value: sheetcore::model::Value::Text("图".into()),
            formula: None,
        },
    );
    sheetcore::xlsx::save(path, &wb).unwrap();
}

#[test]
fn picture_inserted_in_memory_only_is_not_written_until_save() {
    let path = temp_path("mem.xlsx");
    let _ = std::fs::remove_file(&path);
    base_book(&path);
    let before = std::fs::read(&path).unwrap();

    // 只改内存：加一张图，不保存
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    let png = tiny_png();
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (1, 1, 5, 4),
        off: [0; 4],
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(std::sync::Arc::new(png.clone())),
        ext: "png".into(),
        name: "图片 1".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    drop(wb);

    let after = std::fs::read(&path).unwrap();
    assert_eq!(before, after, "没保存就不该动文件");
    assert!(
        !names(&path).iter().any(|n| n.contains("/media/sc")),
        "没保存就不该出现媒体部件"
    );
}

#[test]
fn saved_picture_has_anchor_and_media_and_survives_a_second_save() {
    let path = temp_path("save.xlsx");
    let _ = std::fs::remove_file(&path);
    base_book(&path);
    let png = tiny_png();

    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (2, 3, 7, 6),
        off: [0; 4],
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(std::sync::Arc::new(png.clone())),
        ext: "png".into(),
        name: "图片 1".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save(&path, &wb).unwrap();

    let media: Vec<String> = names(&path)
        .into_iter()
        .filter(|n| n.contains("/media/sc") && n.ends_with(".png"))
        .collect();
    assert_eq!(media.len(), 1, "应写入一个媒体部件：{media:?}");
    assert_eq!(part(&path, &media[0]).unwrap(), png, "媒体字节要原样写回");

    let drawings: Vec<String> = names(&path)
        .into_iter()
        .filter(|n| n.starts_with("xl/drawings/drawing") && n.ends_with(".xml"))
        .collect();
    assert_eq!(drawings.len(), 1, "应有一个 drawing：{drawings:?}");
    let xml = String::from_utf8(part(&path, &drawings[0]).unwrap()).unwrap();
    assert!(xml.contains("<xdr:twoCellAnchor"), "锚点必须是 twoCellAnchor");
    assert!(xml.contains("<xdr:col>3</xdr:col>"), "起始列 3：{xml}");
    assert!(xml.contains("<xdr:row>2</xdr:row>"), "起始行 2：{xml}");
    assert!(xml.contains("<xdr:col>6</xdr:col>"), "结束列 6：{xml}");
    assert!(xml.contains("<xdr:row>7</xdr:row>"), "结束行 7：{xml}");
    assert!(xml.contains("r:embed=\"rIdPic1\""), "图片关系：{xml}");
    let ct = String::from_utf8(part(&path, "[Content_Types].xml").unwrap()).unwrap();
    assert!(ct.contains("Extension=\"png\""), "内容类型要登记 png：{ct}");

    // 再存一次：媒体部件不增生、锚点仍是我们的
    let wb2 = sheetcore::xlsx::load(&path).unwrap();
    let loaded = &wb2.sheets[0].pictures;
    assert_eq!(loaded.len(), 1, "重开应读到一张图");
    assert_eq!(loaded[0].rect, (2, 3, 7, 6), "锚点坐标要一致");
    let mut again = wb2;
    again.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save(&path, &again).unwrap();
    let media2: Vec<String> = names(&path)
        .into_iter()
        .filter(|n| n.contains("/media/sc") && n.ends_with(".png"))
        .collect();
    assert_eq!(media2.len(), 1, "重复保存不该增生媒体：{media2:?}");
}

#[test]
fn moved_picture_rewrites_anchor_and_deleting_it_removes_anchor() {
    let path = temp_path("move.xlsx");
    let _ = std::fs::remove_file(&path);
    base_book(&path);
    let png = tiny_png();
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (1, 1, 3, 3),
        off: [0; 4],
        part: sheetcore::pic_write::memory_part(&png, "png"),
        data: Some(std::sync::Arc::new(png.clone())),
        ext: "png".into(),
        name: "图片 1".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save(&path, &wb).unwrap();

    // 移动：重新打开、改矩形、再存
    let mut wb2 = sheetcore::xlsx::load(&path).unwrap();
    wb2.sheets[0].pictures[0].rect = (10, 2, 14, 8);
    wb2.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save(&path, &wb2).unwrap();
    let reopen = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopen.sheets[0].pictures[0].rect, (10, 2, 14, 8), "移动后的锚点要落盘");

    // 删除：清空图片再存，drawing 里不该再有 pic
    let mut wb3 = reopen;
    wb3.sheets[0].pictures.clear();
    wb3.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save(&path, &wb3).unwrap();
    let drawings: Vec<String> = names(&path)
        .into_iter()
        .filter(|n| n.starts_with("xl/drawings/drawing") && n.ends_with(".xml"))
        .collect();
    for d in drawings {
        let xml = String::from_utf8(part(&path, &d).unwrap()).unwrap();
        assert!(!xml.contains("<xdr:pic"), "删图后不该留下 pic 锚点：{xml}");
    }
}

#[test]
fn two_sheets_saved_together_own_distinct_drawings_through_a_utf16_edit() {
    use sheetcore::{Sheet,model::Workbook,pic::Picture,textbox::TextBox,xlsx};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("two-drawings.xlsx");
    let mut wb = Workbook::new_blank();
    wb.sheets.push(Sheet::new("Second"));
    xlsx::save(&path,&wb).unwrap();
    for pictures_first in [true, false] {
        let mut wb = xlsx::load(&path).unwrap();
        for (index,sheet) in wb.sheets.iter_mut().enumerate() {
            if pictures_first {
                let data = tiny_png();
                sheet.pictures.push(Picture { rect: (index as u32,0,5,5), off: [0;4],
                    part: sheetcore::pic_write::memory_part(&data,"png"), data: Some(data.into()),
                    ext:"png".into(), name: format!("pic{index}"), ..Default::default() });
                sheet.pictures_dirty = true;
            } else {
                assert_eq!(sheet.pictures.len(),1);
                sheet.textboxes.push(TextBox { text:format!("sheet {index}"),..Default::default() });
                sheet.textboxes_dirty = true;
            }
        }
        xlsx::save(&path,&wb).unwrap();
        let drawings: Vec<_> = names(&path).into_iter().filter(|n| n.starts_with("xl/drawings/drawing") && n.ends_with(".xml")).collect();
        assert_eq!(drawings.len(),2);
        if pictures_first {
            for part_name in drawings {
                let xml = String::from_utf8(part(&path,&part_name).unwrap()).unwrap().replace("UTF-8","UTF-16");
                let bytes: Vec<_> = [0xff,0xfe].into_iter().chain(xml.encode_utf16().flat_map(u16::to_le_bytes)).collect();
                sheetcore::patch::append_entry(&path,&part_name,&bytes).unwrap();
            }
        }
    }
    for (index,sheet) in xlsx::load(&path).unwrap().sheets.iter().enumerate() {
        assert_eq!(sheet.pictures.len(),1);
        assert_eq!(sheet.pictures[0].rect.0,index as u32);
        assert_eq!(sheet.textboxes[0].text,format!("sheet {index}"));
    }
}

const IMAGE_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";

/// One anchored picture, or a shape filled with a picture, the way Excel writes them.
fn anchor(row: u32, body: &str) -> String {
    format!(
        "<xdr:twoCellAnchor><xdr:from><xdr:col>1</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{row}</xdr:row>\
<xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>{}</xdr:row>\
<xdr:rowOff>0</xdr:rowOff></xdr:to>{body}<xdr:clientData/></xdr:twoCellAnchor>",
        row + 2
    )
}

fn picture_body(id: u32, name: &str, blip: &str) -> String {
    format!(
        "<xdr:pic><xdr:nvPicPr><xdr:cNvPr id=\"{id}\" name=\"{name}\"/><xdr:cNvPicPr/></xdr:nvPicPr>\
<xdr:blipFill>{blip}<a:stretch><a:fillRect/></a:stretch></xdr:blipFill>\
<xdr:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"9525\" cy=\"9525\"/></a:xfrm>\
<a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom></xdr:spPr></xdr:pic>"
    )
}

/// A saved workbook whose only drawing is replaced by `anchors` and `rels`.
fn book_with_drawing(path: &std::path::Path, anchors: &str, rels: &[(&str, &str)]) {
    let mut wb = sheetcore::model::Workbook::new_blank();
    let cell = sheetcore::model::Cell { value: sheetcore::model::Value::Number(1.0), formula: None };
    wb.sheets[0].set(0, 0, cell);
    wb.sheets[0].pictures.push(sheetcore::pic::Picture {
        rect: (3, 1, 5, 2),
        ext: "png".into(),
        data: Some(std::sync::Arc::new(tiny_png())),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    let seed = path.with_extension("seed.xlsx");
    sheetcore::xlsx::save(&seed, &wb).unwrap();
    let rels: String = rels
        .iter()
        .map(|(id, target)| format!("<Relationship Id=\"{id}\" Type=\"{IMAGE_REL}\" {target}/>"))
        .collect();
    let drawing = format!(
        "<xdr:wsDr xmlns:xdr=\"http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing\" \
xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\">{}</xdr:wsDr>",
        // Excel declares the prefix on every picture instead of once for the drawing.
        anchors.replace("<a:blip ", "<a:blip xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" ")
    );
    let rels = format!(
        "<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">{rels}</Relationships>"
    );
    let mut out = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    let mut media = false;
    for name in names(&seed) {
        let body = match name.as_str() {
            "xl/drawings/drawing1.xml" => drawing.clone().into_bytes(),
            "xl/drawings/_rels/drawing1.xml.rels" => rels.clone().into_bytes(),
            _ => part(&seed, &name).unwrap(),
        };
        let name = if name.starts_with("xl/media/") {
            media = true;
            "xl/media/image1.png".to_owned()
        } else {
            name
        };
        out.start_file(name, options).unwrap();
        std::io::Write::write_all(&mut out, &body).unwrap();
    }
    assert!(media);
    out.finish().unwrap();
}

/// Every relationship id used by the drawing exists, and the other way round for its targets.
fn drawing_after_inserting_a_row(path: &std::path::Path) -> (String, std::collections::HashMap<String, String>) {
    let mut wb = sheetcore::xlsx::load(path).unwrap();
    let insert = sheetcore::structural::Structural::InsertRows { at: 1, n: 1 };
    sheetcore::structural::apply_structural_wb(&mut wb, 0, &insert);
    assert!(wb.sheets[0].pictures_dirty, "the picture moved with its row");
    sheetcore::xlsx::save(path, &wb).unwrap();
    let text = |name: &str| String::from_utf8(part(path, name).unwrap()).unwrap();
    let drawing = text("xl/drawings/drawing1.xml");
    let rels = text("xl/drawings/_rels/drawing1.xml.rels");
    let targets: std::collections::HashMap<String, String> = roxmltree::Document::parse(&rels)
        .unwrap()
        .descendants()
        .filter(|n| n.tag_name().name() == "Relationship")
        .map(|n| (n.attribute("Id").unwrap().to_owned(), n.attribute("Target").unwrap().to_owned()))
        .collect();
    let parsed = roxmltree::Document::parse(&drawing).unwrap();
    for node in parsed.descendants() {
        for attribute in node.attributes().filter(|a| a.namespace().is_some_and(|ns| ns.ends_with("/relationships"))) {
            assert!(targets.contains_key(attribute.value()), "{} has no target: {rels}", attribute.value());
        }
    }
    (drawing, targets)
}

/// A picture whose file was lost long ago shows as a red cross in Excel. The rest of the
/// workbook can still be edited, and the lost link stays as it was.
#[test]
fn a_picture_that_was_already_lost_does_not_block_saving() {
    let path = temp_path("lost.xlsx");
    let anchors = anchor(3, &picture_body(2, "Lost", "<a:blip r:embed=\"rId1\"/>"))
        + &anchor(8, &picture_body(3, "Kept", "<a:blip r:embed=\"rId2\"/>"));
    book_with_drawing(
        &path,
        &anchors,
        &[("rId1", "Target=\"../NULL\""), ("rId2", "Target=\"../media/image1.png\"")],
    );
    for round in 0..2 {
        let (drawing, targets) = drawing_after_inserting_a_row(&path);
        assert_eq!(drawing.matches("<xdr:pic>").count(), 2, "round {round}");
        assert!(targets.values().any(|t| t == "../NULL"), "round {round}: {targets:?}");
        assert!(targets.values().any(|t| t.ends_with("/image1.png")), "round {round}: {targets:?}");
        assert_eq!(sheetcore::xlsx::load(&path).unwrap().sheets[0].pictures.len(), 2);
    }
    // A picture that is missing for any other reason is still refused.
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    wb.sheets[0].pictures[0].part = "xl/media/not_downloaded.png".into();
    wb.sheets[0].pictures_dirty = true;
    let before = std::fs::read(&path).unwrap();
    let error = sheetcore::xlsx::save(&path, &wb).unwrap_err();
    assert!(format!("{error:#}").contains("not_downloaded.png"), "{error:#}");
    assert_eq!(std::fs::read(&path).unwrap(), before);
}

/// The most common case of all: a picture inserted in Excel and a new row above it.
#[test]
fn a_moved_picture_keeps_its_look_and_can_be_replaced() {
    let path = temp_path("moved.xlsx");
    let body = picture_body(2, "Logo", "<a:blip r:embed=\"rId1\"/>")
        .replace("name=\"Logo\"", "name=\"Logo\" descr=\"Company logo\"")
        .replace("</xdr:spPr>", "<a:ln w=\"9525\"><a:solidFill><a:srgbClr val=\"FF0000\"/></a:solidFill></a:ln></xdr:spPr>");
    let first = anchor(3, &body);
    let one_cell = first
        .replace("twoCellAnchor", "oneCellAnchor")
        .replace(&first[first.find("<xdr:to>").unwrap()..first.find("<xdr:pic>").unwrap()], "<xdr:ext cx=\"990600\" cy=\"419100\"/>");
    let image = ("rId1", "Target=\"../media/image1.png\"");
    book_with_drawing(&path, &(first + &one_cell.replace("<xdr:row>3<", "<xdr:row>9<")), &[image]);
    let before = sheetcore::xlsx::load(&path).unwrap().sheets[0].pictures.clone();
    let (drawing, _) = drawing_after_inserting_a_row(&path);
    let after = sheetcore::xlsx::load(&path).unwrap();
    for (old, new) in before.iter().zip(&after.sheets[0].pictures) {
        let (r1, c1, r2, c2) = old.rect;
        assert_eq!((new.rect, new.off), ((r1 + 1, c1, r2 + 1, c2), old.off));
    }
    assert_eq!(drawing.matches("descr=\"Company logo\"").count(), 2);
    assert_eq!(drawing.matches("FF0000").count(), 2);
    assert_eq!(drawing.matches("<xdr:oneCellAnchor>").count(), 1);

    // A new picture is written from scratch and has to be readable on its own.
    let mut wb = after;
    wb.sheets[0].pictures[0].data = Some(std::sync::Arc::new([tiny_png(), b"x".to_vec()].concat()));
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save(&path, &wb).unwrap();
    let (_, targets) = drawing_after_inserting_a_row(&path);
    assert_eq!(targets.len(), 2);
}

/// Linked pictures, vector originals and picture fills refer to images outside the picture list.
#[test]
fn moving_a_picture_keeps_the_images_other_objects_use() {
    let path = temp_path("linked.xlsx");
    let svg = "<a:blip r:embed=\"rId1\"><a:extLst><a:ext uri=\"{96DAC541-7B7A-43D3-8B79-37D633B846F1}\">\
<asvg:svgBlip xmlns:asvg=\"http://schemas.microsoft.com/office/drawing/2016/SVG/main\" r:embed=\"rId3\"/>\
</a:ext></a:extLst></a:blip>";
    let shape = "<xdr:sp><xdr:nvSpPr><xdr:cNvPr id=\"5\" name=\"Filled\"/><xdr:cNvSpPr/></xdr:nvSpPr>\
<xdr:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"9525\" cy=\"9525\"/></a:xfrm><a:prstGeom prst=\"rect\">\
<a:avLst/></a:prstGeom><a:blipFill><a:blip r:embed=\"rId4\"/><a:stretch/></a:blipFill></xdr:spPr></xdr:sp>";
    let anchors = anchor(0, &picture_body(2, "Vector", svg))
        + &anchor(4, &picture_body(3, "Linked", "<a:blip r:link=\"rId2\"/>"))
        + &anchor(8, &picture_body(4, "Moved", "<a:blip r:embed=\"rId1\"/>"))
        + &anchor(12, shape);
    book_with_drawing(
        &path,
        &anchors,
        &[
            ("rId1", "Target=\"../media/image1.png\""),
            ("rId2", "Target=\"file:///C:/logo.png\" TargetMode=\"External\""),
            ("rId3", "Target=\"../media/image1.png\""),
            ("rId4", "Target=\"../media/image1.png\""),
        ],
    );
    for round in 0..2 {
        let (drawing, targets) = drawing_after_inserting_a_row(&path);
        for name in ["Linked", "Filled"] {
            assert_eq!(drawing.matches(&format!("name=\"{name}\"")).count(), 1, "round {round}: {name}");
        }
        assert_eq!(drawing.matches("<xdr:pic>").count(), 3, "round {round}");
        assert!(targets.values().any(|t| t == "file:///C:/logo.png"), "round {round}: {targets:?}");
        // The linked picture moves with its row like the others.
        let linked = &drawing[..drawing.find("name=\"Linked\"").unwrap()];
        let linked = &linked[linked.rfind("<xdr:twoCellAnchor").unwrap()..];
        for row in [5 + round, 7 + round] {
            assert!(linked.contains(&format!("<xdr:row>{row}</xdr:row>")), "round {round}: {linked}");
        }
    }
}

/// openpyxl and similar programs write drawings without the usual prefixes. Objects added to
/// such a drawing, and moved later, have to stay readable for Excel.
#[test]
fn objects_added_to_an_unprefixed_drawing_stay_readable() {
    let path = temp_path("unprefixed.xlsx");
    let body = picture_body(2, "Logo", "<a:blip r:embed=\"rId1\"/>");
    book_with_drawing(&path, &anchor(3, &body), &[("rId1", "Target=\"../media/image1.png\"")]);
    let drawing = String::from_utf8(part(&path, "xl/drawings/drawing1.xml").unwrap()).unwrap();
    let drawing = drawing
        .replace(" xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\"", "")
        .replace("xmlns:xdr=", "xmlns=")
        .replace("xdr:", "")
        .replace("<pic>", "<pic xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\">");
    roxmltree::Document::parse(&drawing).unwrap();
    let parts: Vec<_> = names(&path).into_iter().map(|n| (part(&path, &n).unwrap(), n)).collect();
    let mut out = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
    for (bytes, name) in parts {
        let bytes = if name == "xl/drawings/drawing1.xml" { drawing.clone().into_bytes() } else { bytes };
        out.start_file(name, zip::write::SimpleFileOptions::default()).unwrap();
        std::io::Write::write_all(&mut out, &bytes).unwrap();
    }
    out.finish().unwrap();

    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    let sheet = &mut wb.sheets[0];
    assert_eq!(sheet.pictures.len(), 1);
    sheet.pictures.push(sheetcore::pic::Picture {
        rect: (20, 1, 24, 2),
        ext: "png".into(),
        data: Some(std::sync::Arc::new([tiny_png(), b"y".to_vec()].concat())),
        ..Default::default()
    });
    sheet.pictures_dirty = true;
    sheet.charts.push(sheetcore::charts::Chart { anchor: (30, 1, 40, 5), ..Default::default() });
    sheet.charts_dirty = true;
    sheet.textboxes.push(sheetcore::textbox::TextBox {
        id: 90,
        text: "note".into(),
        from: (1, 0, 45, 0),
        to: (3, 0, 48, 0),
        ..Default::default()
    });
    sheet.textboxes_dirty = true;
    sheetcore::xlsx::save(&path, &wb).unwrap();
    for round in 1..3 {
        drawing_after_inserting_a_row(&path);
        let wb = sheetcore::xlsx::load(&path).unwrap();
        let sheet = &wb.sheets[0];
        assert_eq!((sheet.pictures.len(), sheet.charts.len(), sheet.textboxes.len()), (2, 1, 1));
        assert_eq!(sheet.charts[0].anchor, (30 + round, 1, 40 + round, 5), "round {round}");
        assert_eq!(sheet.pictures[1].rect, (20 + round, 1, 24 + round, 2), "round {round}");
        assert_eq!(sheet.textboxes[0].from.2, 45 + round, "round {round}");
    }
}
