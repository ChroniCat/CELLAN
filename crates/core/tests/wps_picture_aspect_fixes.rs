//! Regression tests for WPS floating picture aspect-ratio & anchor defects:
//! - [C1] `PicturePlacement` (`TwoCell { edit_as }`, `OneCell`, `Absolute`) + post-layout `rect` reconciliation
//! - [M2] Prefix-agnostic drawing XML parsing & direct-child `<ext>` priority over `<a:xfrm><a:ext>`
//! - [H1] Lossless save-back (`pic_write`), placement-aware structural shifts (`structural`),
//!        and backwards-compatible collab/undo sync (`canvas_sync`, `axis_structural_sync`)
//! - [H4] Print/PDF `OneCell`/`Absolute` fixed EMU geometry + `TwoCell` clamped offsets
//! - [L1] `flip_h` / `flip_v` parsing, save-back, and sync roundtrip

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;

use sheetcore::axis_structural_sync::AxisStructuralPatch;
use sheetcore::canvas_sync::{CanvasObjectsPatch, PortablePictureMeta};
use sheetcore::layout::Axis;
use sheetcore::model::{Cell, Value, Workbook};
use sheetcore::pic::{EMU_PER_PX, Picture, PicturePlacement, px_to_emu};
use sheetcore::print::{page_ops_with, paginate};
use sheetcore::structural::{Structural, apply_structural_wb};
use sheetcore::textbox::AnchorEditAs;

/// Minimal valid 1x1 PNG (67 bytes).
const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

fn read_part_str(path: &Path, part: &str) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(f).unwrap();
    let mut entry = zip.by_name(part).unwrap();
    let mut s = String::new();
    entry.read_to_string(&mut s).unwrap();
    s
}

fn find_drawing_part(path: &Path) -> String {
    let f = std::fs::File::open(path).unwrap();
    let mut zip = zip::ZipArchive::new(f).unwrap();
    for i in 0..zip.len() {
        let name = zip.by_index(i).unwrap().name().unwrap().into_owned();
        if name.starts_with("xl/drawings/drawing") && name.ends_with(".xml") {
            return name;
        }
    }
    panic!("no drawing part found in {}", path.display());
}

/// Create a valid `.xlsx` with custom sheet layout and an injected `drawing1.xml` + `drawing1.xml.rels`.
fn make_book_with_drawing(
    path: &Path,
    setup_sheet: impl FnOnce(&mut sheetcore::model::Sheet),
    drawing_xml: &str,
    draw_rels_xml: &str,
    media_parts: &[(&str, &[u8])],
) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(
        0,
        0,
        Cell {
            value: Value::Text("anchor".into()),
            formula: None,
        },
    );
    setup_sheet(&mut wb.sheets[0]);
    wb.sheets[0].layout_dirty = true;
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();

    let sheet_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rIdDraw1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"/>"#,
        r#"</Relationships>"#,
    );
    let sheet_xml = read_part_str(path, "xl/worksheets/sheet1.xml").replace(
        "</worksheet>",
        r#"<drawing xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rIdDraw1"/></worksheet>"#,
    );
    let ct_xml = read_part_str(path, "[Content_Types].xml").replace(
        "</Types>",
        concat!(
            r#"<Default Extension="png" ContentType="image/png"/>"#,
            r#"<Override PartName="/xl/drawings/drawing1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/>"#,
            "</Types>",
        ),
    );
    let mut parts: Vec<(String, Vec<u8>)> = vec![
        ("xl/drawings/drawing1.xml".into(), drawing_xml.as_bytes().to_vec()),
        (
            "xl/drawings/_rels/drawing1.xml.rels".into(),
            draw_rels_xml.as_bytes().to_vec(),
        ),
        (
            "xl/worksheets/_rels/sheet1.xml.rels".into(),
            sheet_rels.as_bytes().to_vec(),
        ),
        ("xl/worksheets/sheet1.xml".into(), sheet_xml.into_bytes()),
        ("[Content_Types].xml".into(), ct_xml.into_bytes()),
    ];
    for &(name, bytes) in media_parts {
        parts.push((name.to_string(), bytes.to_vec()));
    }
    sheetcore::fixups::write_parts(path, &parts).unwrap();
}

#[test]
fn c1_one_cell_anchor_preserves_exact_emu_and_reconciles_on_tall_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("one_cell_tall_rows.xlsx");

    // 200px x 100px picture anchored at (row=1, col=1) with (dx1=10px, dy1=20px).
    // Note trap `<a:xfrm><a:ext cx="0" cy="0"/></a:xfrm>` inside spPr must be ignored!
    let drawing = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" "#,
        r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
        r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
        r#"<xdr:oneCellAnchor>"#,
        r#"<xdr:from><xdr:col>1</xdr:col><xdr:colOff>95250</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>190500</xdr:rowOff></xdr:from>"#,
        r#"<xdr:ext cx="1905000" cy="952500"/>"#,
        r#"<xdr:pic><xdr:nvPicPr><xdr:cNvPr id="2" name="TallRowPic"/><xdr:cNvPicPr/></xdr:nvPicPr>"#,
        r#"<xdr:blipFill><a:blip r:embed="rId1"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill>"#,
        r#"<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr>"#,
        r#"</xdr:pic><xdr:clientData/></xdr:oneCellAnchor></xdr:wsDr>"#,
    );
    let draw_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>"#,
        r#"</Relationships>"#,
    );

    make_book_with_drawing(
        &path,
        |sh| {
            // Make rows 0..5 tall (140px each) while columns stay default 72px.
            for r in 0..6 {
                sh.rows.set(r, 140.0);
            }
        },
        drawing,
        draw_rels,
        &[("xl/media/image1.png", PNG_1X1)],
    );

    let wb = sheetcore::xlsx::load(&path).unwrap();
    let sh = &wb.sheets[0];
    assert_eq!(sh.pictures.len(), 1);
    let pic = &sh.pictures[0];
    assert_eq!(
        pic.placement,
        PicturePlacement::OneCell {
            width_emu: 1_905_000,
            height_emu: 952_500,
        },
        "OneCell must preserve exact direct-child <ext> EMUs"
    );
    // Top-left is (row 1, col 1), y0 = 140 + 20 = 160, y1 = 260 < 280 -> entirely inside row 1!
    // x0 = 72 + 10 = 82, x1 = 282 -> col 3 (pos=216, end=288).
    assert_eq!(pic.rect, (1, 1, 1, 3), "reconciled rect must use real 140px rows & 72px cols");
    assert_eq!(pic.off[0], 95_250);
    assert_eq!(pic.off[1], 190_500);

    let (x0, y0, x1, y1) = pic.bounds_px(&sh.cols, &sh.rows);
    assert!((x1 - x0 - 200.0).abs() < 0.01, "expected 200px width, got {}", x1 - x0);
    assert!((y1 - y0 - 100.0).abs() < 0.01, "expected 100px height (no vertical stretch), got {}", y1 - y0);
}

#[test]
fn c1_absolute_anchor_preserves_exact_emu_and_reconciles_on_custom_layout() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absolute_custom_layout.xlsx");

    // x=150px (1428750), y=100px (952500), w=300px (2857500), h=150px (1428750)
    let drawing = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<xdr:wsDr xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" "#,
        r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
        r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
        r#"<xdr:absoluteAnchor>"#,
        r#"<xdr:pos x="1428750" y="952500"/>"#,
        r#"<xdr:ext cx="2857500" cy="1428750"/>"#,
        r#"<xdr:pic><xdr:nvPicPr><xdr:cNvPr id="2" name="AbsPic"/><xdr:cNvPicPr/></xdr:nvPicPr>"#,
        r#"<xdr:blipFill><a:blip r:embed="rId1"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill>"#,
        r#"<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr>"#,
        r#"</xdr:pic><xdr:clientData/></xdr:absoluteAnchor></xdr:wsDr>"#,
    );
    let draw_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>"#,
        r#"</Relationships>"#,
    );

    make_book_with_drawing(
        &path,
        |sh| {
            for r in 0..10 {
                sh.rows.set(r, 80.0);
            }
            for c in 0..10 {
                sh.cols.set(c, 100.0);
            }
        },
        drawing,
        draw_rels,
        &[("xl/media/image1.png", PNG_1X1)],
    );

    let wb = sheetcore::xlsx::load(&path).unwrap();
    let sh = &wb.sheets[0];
    let pic = &sh.pictures[0];
    assert_eq!(
        pic.placement,
        PicturePlacement::Absolute {
            x_emu: 1_428_750,
            y_emu: 952_500,
            width_emu: 2_857_500,
            height_emu: 1_428_750,
        }
    );
    // y: 100..250 on 80px rows -> row 1..3; x: 150..450 on 100px cols -> col 1..4.
    assert_eq!(pic.rect, (1, 1, 3, 4));
    let (x0, y0, x1, y1) = pic.bounds_px(&sh.cols, &sh.rows);
    assert!((x0 - 150.0).abs() < 0.01 && (y0 - 100.0).abs() < 0.01);
    assert!((x1 - 450.0).abs() < 0.01 && (y1 - 250.0).abs() < 0.01);
}

#[test]
fn c1_and_h1_all_placement_variants_and_edit_as_save_and_roundtrip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("all_placements.xlsx");

    let mut wb = Workbook::new_blank();
    let png = Arc::new(PNG_1X1.to_vec());
    let part = sheetcore::pic_write::memory_part(&png, "png");
    wb.sheets[0].pictures = vec![
        Picture {
            rect: (1, 1, 3, 3),
            off: [10_000, 20_000, 30_000, 40_000],
            placement: PicturePlacement::TwoCell {
                edit_as: AnchorEditAs::TwoCell,
            },
            part: part.clone(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "TwoCellDefault".into(),
            ..Default::default()
        },
        Picture {
            rect: (4, 1, 6, 3),
            off: [0, 0, 50_000, 60_000],
            placement: PicturePlacement::TwoCell {
                edit_as: AnchorEditAs::OneCell,
            },
            part: part.clone(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "TwoCellOneCell".into(),
            ..Default::default()
        },
        Picture {
            rect: (7, 1, 9, 3),
            off: [0; 4],
            placement: PicturePlacement::TwoCell {
                edit_as: AnchorEditAs::Absolute,
            },
            part: part.clone(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "TwoCellAbsolute".into(),
            ..Default::default()
        },
        Picture {
            rect: (10, 2, 10, 2),
            off: [95_250, 47_625, 0, 0],
            placement: PicturePlacement::OneCell {
                width_emu: 1_905_000,
                height_emu: 952_500,
            },
            part: part.clone(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "OneCellExact".into(),
            flip_h: true,
            flip_v: false,
            ..Default::default()
        },
        Picture {
            rect: (0, 0, 1, 1),
            off: [0; 4],
            placement: PicturePlacement::Absolute {
                x_emu: 476_250,
                y_emu: 285_750,
                width_emu: 1_428_750,
                height_emu: 714_375,
            },
            part,
            data: Some(png),
            ext: "png".into(),
            name: "AbsoluteExact".into(),
            flip_h: false,
            flip_v: true,
            ..Default::default()
        },
    ];
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    let draw_part = find_drawing_part(&path);
    let draw_xml = read_part_str(&path, &draw_part);
    roxmltree::Document::parse(&draw_xml).expect("emitted drawing XML must be valid");
    assert!(draw_xml.contains(r#"editAs="twoCell""#), "missing editAs=twoCell: {draw_xml}");
    assert!(draw_xml.contains(r#"editAs="oneCell""#), "missing editAs=oneCell: {draw_xml}");
    assert!(draw_xml.contains(r#"editAs="absolute""#), "missing editAs=absolute: {draw_xml}");
    assert!(draw_xml.contains("<xdr:oneCellAnchor "), "missing oneCellAnchor: {draw_xml}");
    assert!(draw_xml.contains("<xdr:absoluteAnchor "), "missing absoluteAnchor: {draw_xml}");
    assert!(draw_xml.contains(r#"flipH="1""#), "missing flipH=1: {draw_xml}");
    assert!(draw_xml.contains(r#"flipV="1""#), "missing flipV=1: {draw_xml}");

    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    let pics = &reloaded.sheets[0].pictures;
    assert_eq!(pics.len(), 5);
    assert_eq!(
        pics[0].placement,
        PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::TwoCell
        }
    );
    assert_eq!(
        pics[1].placement,
        PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::OneCell
        }
    );
    assert_eq!(
        pics[2].placement,
        PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::Absolute
        }
    );
    assert_eq!(
        pics[3].placement,
        PicturePlacement::OneCell {
            width_emu: 1_905_000,
            height_emu: 952_500
        }
    );
    assert_eq!((pics[3].rect.0, pics[3].rect.1), (10, 2));
    assert_eq!((pics[3].off[0], pics[3].off[1]), (95_250, 47_625));
    assert_eq!((pics[3].flip_h, pics[3].flip_v), (true, false));

    assert_eq!(
        pics[4].placement,
        PicturePlacement::Absolute {
            x_emu: 476_250,
            y_emu: 285_750,
            width_emu: 1_428_750,
            height_emu: 714_375
        }
    );
    assert_eq!((pics[4].flip_h, pics[4].flip_v), (false, true));
}

#[test]
fn m2_and_l1_prefix_agnostic_parsing_direct_child_ext_and_in_place_resize_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("custom_prefixes.xlsx");

    let drawing = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<d:wsDr xmlns:d="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" "#,
        r#"xmlns:a1="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
        r#"xmlns:rel="http://schemas.openxmlformats.org/officeDocument/2006/relationships" "#,
        r#"xmlns:ac="http://schemas.openxmlformats.org/markup-compatibility/2006">"#,
        // Top-level AlternateContent wrapper with custom prefix must be skipped.
        r#"<ac:AlternateContent><ac:Choice Requires="cx1"><d:twoCellAnchor>"#,
        r#"<d:from><d:col>0</d:col><d:colOff>0</d:colOff><d:row>0</d:row><d:rowOff>0</d:rowOff></d:from>"#,
        r#"<d:to><d:col>1</d:col><d:colOff>0</d:colOff><d:row>1</d:row><d:rowOff>0</d:rowOff></d:to>"#,
        r#"<d:pic><d:nvPicPr><d:cNvPr id="99" name="WrappedShouldSkip"/><d:cNvPicPr/></d:nvPicPr>"#,
        r#"<d:blipFill><a1:blip rel:embed="rId1"/></d:blipFill></d:pic><d:clientData/></d:twoCellAnchor></ac:Choice></ac:AlternateContent>"#,
        // Custom-prefixed oneCellAnchor with direct-child <d:ext> and spPr trap <a1:ext cx="0" cy="0"/> + rot/flipH/flipV/srcRect + custom border.
        r#"<d:oneCellAnchor>"#,
        r#"<d:from><d:col>2</d:col><d:colOff>95250</d:colOff><d:row>3</d:row><d:rowOff>47625</d:rowOff></d:from>"#,
        r#"<d:ext cx="1905000" cy="952500"/>"#,
        r#"<d:pic><d:nvPicPr><d:cNvPr id="7" name="自定义前缀图" descr="KeepDescr"/><d:cNvPicPr/></d:nvPicPr>"#,
        r#"<d:blipFill><a1:blip rel:embed="rId1"/><a1:srcRect l="10000" t="20000" r="5000" b="15000"/><a1:stretch><a1:fillRect/></a1:stretch></d:blipFill>"#,
        r#"<d:spPr><a1:xfrm rot="10800000" flipH="1" flipV="1"><a1:off x="0" y="0"/><a1:ext cx="0" cy="0"/></a1:xfrm>"#,
        r#"<a1:prstGeom prst="rect"><a1:avLst/></a1:prstGeom><a1:ln w="9525"><a1:solidFill><a1:srgbClr val="112233"/></a1:solidFill></a1:ln></d:spPr>"#,
        r#"</d:pic><d:clientData/></d:oneCellAnchor>"#,
        // Custom-prefixed absoluteAnchor with flipH="true".
        r#"<d:absoluteAnchor>"#,
        r#"<d:pos x="952500" y="476250"/><d:ext cx="1428750" cy="762000"/>"#,
        r#"<d:pic><d:nvPicPr><d:cNvPr id="8" name="自定义绝对图" descr="AbsDescr"/><d:cNvPicPr/></d:nvPicPr>"#,
        r#"<d:blipFill><a1:blip rel:embed="rId2"/><a1:stretch><a1:fillRect/></a1:stretch></d:blipFill>"#,
        r#"<d:spPr><a1:xfrm flipH="true"><a1:off x="0" y="0"/><a1:ext cx="0" cy="0"/></a1:xfrm>"#,
        r#"<a1:prstGeom prst="rect"><a1:avLst/></a1:prstGeom></d:spPr>"#,
        r#"</d:pic><d:clientData/></d:absoluteAnchor>"#,
        // Non-picture shape with custom prefix must be excluded from pictures.
        r#"<d:twoCellAnchor editAs="oneCell"><d:from><d:col>0</d:col><d:colOff>0</d:colOff><d:row>0</d:row><d:rowOff>0</d:rowOff></d:from>"#,
        r#"<d:to><d:col>1</d:col><d:colOff>0</d:colOff><d:row>1</d:row><d:rowOff>0</d:rowOff></d:to>"#,
        r#"<d:sp><d:nvSpPr><d:cNvPr id="9" name="Shape"/><d:cNvSpPr/></d:nvSpPr><d:spPr/></d:sp><d:clientData/></d:twoCellAnchor>"#,
        r#"</d:wsDr>"#,
    );
    let draw_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>"#,
        r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image2.png"/>"#,
        r#"</Relationships>"#,
    );

    make_book_with_drawing(
        &path,
        |_| {},
        drawing,
        draw_rels,
        &[("xl/media/image1.png", PNG_1X1), ("xl/media/image2.png", PNG_1X1)],
    );

    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets[0].pictures.len(), 2, "must load exactly the 2 standalone custom-prefixed pictures");
    let p0 = &wb.sheets[0].pictures[0];
    assert_eq!(p0.name, "自定义前缀图");
    assert_eq!((p0.rect.0, p0.rect.1), (3, 2));
    assert_eq!((p0.off[0], p0.off[1]), (95_250, 47_625));
    assert_eq!(
        p0.placement,
        PicturePlacement::OneCell {
            width_emu: 1_905_000,
            height_emu: 952_500
        }
    );
    assert!((p0.rot_deg - 180.0).abs() < 0.01);
    assert!(p0.flip_h && p0.flip_v);
    assert!((p0.crop[0] - 0.10).abs() < 1e-4 && (p0.crop[1] - 0.20).abs() < 1e-4);
    assert!((p0.crop[2] - 0.05).abs() < 1e-4 && (p0.crop[3] - 0.15).abs() < 1e-4);

    let p1 = &wb.sheets[0].pictures[1];
    assert_eq!(p1.name, "自定义绝对图");
    assert_eq!(
        p1.placement,
        PicturePlacement::Absolute {
            x_emu: 952_500,
            y_emu: 476_250,
            width_emu: 1_428_750,
            height_emu: 762_000,
        }
    );
    assert!(p1.flip_h && !p1.flip_v);

    // Move + resize BOTH custom-prefixed pictures -> in-place patch must preserve custom `d:` prefix,
    // `descr`, border `112233`, and update direct-child `<d:from>`, `<d:pos>`, `<d:ext>` without clobbering `<a1:xfrm>`.
    wb.sheets[0].pictures[0].rect.0 = 5;
    wb.sheets[0].pictures[0].rect.1 = 4;
    wb.sheets[0].pictures[0].placement = PicturePlacement::OneCell {
        width_emu: 2_381_250,
        height_emu: 1_143_000,
    };
    wb.sheets[0].pictures[1].placement = PicturePlacement::Absolute {
        x_emu: 1_143_000,
        y_emu: 571_500,
        width_emu: 1_905_000,
        height_emu: 952_500,
    };
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    let saved_xml = read_part_str(&path, "xl/drawings/drawing1.xml");
    roxmltree::Document::parse(&saved_xml).expect("patched custom-prefixed drawing must stay valid XML");
    assert!(saved_xml.contains("<d:oneCellAnchor>"), "must keep <d:oneCellAnchor>: {saved_xml}");
    assert!(saved_xml.contains("<d:absoluteAnchor>"), "must keep <d:absoluteAnchor>: {saved_xml}");
    assert!(saved_xml.contains(r#"descr="KeepDescr""#), "must keep descr: {saved_xml}");
    assert!(saved_xml.contains("112233"), "must keep custom border: {saved_xml}");
    assert!(saved_xml.contains(r#"<d:ext cx="2381250" cy="1143000"/>"#), "must patch direct-child d:ext: {saved_xml}");
    assert!(saved_xml.contains(r#"<d:pos x="1143000" y="571500"/>"#), "must patch direct-child d:pos: {saved_xml}");
    assert!(saved_xml.contains(r#"<a1:ext cx="0" cy="0"/>"#), "must NOT clobber spPr/xfrm/ext: {saved_xml}");

    // Flip toggle must NOT reuse old anchor verbatim; updated flip flag must roundtrip.
    let mut wb2 = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(
        wb2.sheets[0].pictures[0].placement,
        PicturePlacement::OneCell {
            width_emu: 2_381_250,
            height_emu: 1_143_000,
        }
    );
    assert_eq!((wb2.sheets[0].pictures[0].rect.0, wb2.sheets[0].pictures[0].rect.1), (5, 4));
    assert_eq!(
        wb2.sheets[0].pictures[1].placement,
        PicturePlacement::Absolute {
            x_emu: 1_143_000,
            y_emu: 571_500,
            width_emu: 1_905_000,
            height_emu: 952_500,
        }
    );
    wb2.sheets[0].pictures[1].flip_h = false;
    wb2.sheets[0].pictures[1].flip_v = true;
    wb2.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb2).unwrap();

    let wb3 = sheetcore::xlsx::load(&path).unwrap();
    assert!(!wb3.sheets[0].pictures[1].flip_h && wb3.sheets[0].pictures[1].flip_v);
}

#[test]
fn h1_structural_shifts_respect_all_picture_placement_modes() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    sh.rows.set(3, 60.0); // tall interior row
    sh.cols.set(2, 120.0); // wide interior col

    let png = Arc::new(PNG_1X1.to_vec());
    let part = sheetcore::pic_write::memory_part(&png, "png");

    // 0: Absolute
    let mut p_abs = Picture {
        placement: PicturePlacement::Absolute {
            x_emu: px_to_emu(100.0),
            y_emu: px_to_emu(60.0),
            width_emu: px_to_emu(160.0),
            height_emu: px_to_emu(80.0),
        },
        part: part.clone(),
        data: Some(png.clone()),
        ..Default::default()
    };
    p_abs.reconcile_rect(&sh.cols, &sh.rows);

    // 1: TwoCell { edit_as: Absolute }
    let p_tc_abs = Picture {
        rect: (2, 1, 5, 3),
        off: [0; 4],
        placement: PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::Absolute,
        },
        part: part.clone(),
        data: Some(png.clone()),
        ..Default::default()
    };

    let fixed_px = p_tc_abs.bounds_px(&sh.cols, &sh.rows);

    // 2: OneCell (anchored at row 2, col 1; exact 200x100 px)
    let mut p_one = Picture {
        rect: (2, 1, 2, 1),
        off: [px_to_emu(5.0), px_to_emu(4.0), 0, 0],
        placement: PicturePlacement::OneCell {
            width_emu: px_to_emu(200.0),
            height_emu: px_to_emu(100.0),
        },
        part: part.clone(),
        data: Some(png.clone()),
        ..Default::default()
    };
    p_one.reconcile_rect(&sh.cols, &sh.rows);

    // 3: TwoCell { edit_as: OneCell } spanning rows 2..5 (height = 18 + 60 + 18 = 96px), cols 1..3 (width = 72 + 120 = 192px)
    let p_tc_one = Picture {
        rect: (2, 1, 5, 3),
        off: [0; 4],
        placement: PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::OneCell,
        },
        part: part.clone(),
        data: Some(png.clone()),
        ..Default::default()
    };
    let (ox0, oy0, ox1, oy1) = p_tc_one.bounds_px(&sh.cols, &sh.rows);
    let orig_tc_one_w = ox1 - ox0;
    let orig_tc_one_h = oy1 - oy0;
    assert!((orig_tc_one_h - 96.0).abs() < 0.01);
    assert!((orig_tc_one_w - 192.0).abs() < 0.01);

    // 4: TwoCell { edit_as: TwoCell }
    let p_tc_two = Picture {
        rect: (2, 1, 5, 3),
        off: [0; 4],
        placement: PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::TwoCell,
        },
        part,
        data: Some(png),
        ..Default::default()
    };

    sh.pictures = vec![p_abs.clone(), p_tc_abs.clone(), p_one.clone(), p_tc_one, p_tc_two];

    // Step 1: Insert 2 rows ABOVE all pictures (at row 0).
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 0, n: 2 });
    {
        let sh = &wb.sheets[0];
        // Absolute & TwoCell(Absolute): untouched!
        assert_eq!(sh.pictures[0].placement, p_abs.placement);
        assert_eq!(sh.pictures[0].rect, p_abs.rect);
        assert_eq!(sh.pictures[1].bounds_px(&sh.cols, &sh.rows), fixed_px);
        // OneCell: top-left shifts 2 -> 4, exact EMUs unchanged!
        assert_eq!((sh.pictures[2].rect.0, sh.pictures[2].rect.1), (4, 1));
        assert_eq!(sh.pictures[2].placement, p_one.placement);
        // TwoCell(OneCell): rigid shift 2..5 -> 4..7 with zero EMU drift!
        assert_eq!(sh.pictures[3].rect, (4, 1, 7, 3));
        assert_eq!(sh.pictures[3].off, [0; 4]);
        // TwoCell(TwoCell): normal shift 2..5 -> 4..7!
        assert_eq!(sh.pictures[4].rect, (4, 1, 7, 3));
    }

    // Step 2: Insert 3 rows INSIDE the pictures (at row 5, inside 4..7).
    apply_structural_wb(&mut wb, 0, &Structural::InsertRows { at: 5, n: 3 });
    {
        let sh = &wb.sheets[0];
        // Absolute & TwoCell(Absolute): untouched!
        assert_eq!(sh.pictures[0].placement, p_abs.placement);
        assert_eq!(sh.pictures[1].bounds_px(&sh.cols, &sh.rows), fixed_px);
        // OneCell: top-left stays row 4, exact 200x100px unchanged!
        assert_eq!((sh.pictures[2].rect.0, sh.pictures[2].rect.1), (4, 1));
        let (x0, y0, x1, y1) = sh.pictures[2].bounds_px(&sh.cols, &sh.rows);
        assert!((x1 - x0 - 200.0).abs() < 0.01 && (y1 - y0 - 100.0).abs() < 0.01);
        // TwoCell(OneCell): top-left stays row 4, pixel height preserved at 96px (NOT stretched)!
        assert_eq!(sh.pictures[3].rect.0, 4);
        let (_, ny0, _, ny1) = sh.pictures[3].bounds_px(&sh.cols, &sh.rows);
        assert!(
            (ny1 - ny0 - orig_tc_one_h).abs() < 0.5,
            "TwoCell(OneCell) must preserve pixel height {orig_tc_one_h}, got {}",
            ny1 - ny0
        );
        // TwoCell(TwoCell): stretched 4..7 -> 4..10!
        assert_eq!(sh.pictures[4].rect, (4, 1, 10, 3));
    }

    // Step 3: Insert 2 cols INSIDE the pictures (at col 2, inside 1..3).
    apply_structural_wb(&mut wb, 0, &Structural::InsertCols { at: 2, n: 2 });
    {
        let sh = &wb.sheets[0];
        assert_eq!(sh.pictures[0].placement, p_abs.placement);
        assert_eq!(sh.pictures[1].bounds_px(&sh.cols, &sh.rows), fixed_px);
        assert_eq!(sh.pictures[2].rect.1, 1);
        assert_eq!(sh.pictures[2].placement, p_one.placement);
        assert_eq!(sh.pictures[3].rect.1, 1);
        let (nx0, _, nx1, _) = sh.pictures[3].bounds_px(&sh.cols, &sh.rows);
        assert!(
            (nx1 - nx0 - orig_tc_one_w).abs() < 0.5,
            "TwoCell(OneCell) must preserve pixel width {orig_tc_one_w}, got {}",
            nx1 - nx0
        );
        assert_eq!(sh.pictures[4].rect.3, 5);
    }
}

#[test]
fn h1_collab_and_structural_undo_preserve_placement_and_flips_backwards_compat() {
    // 1. Legacy JSON without `placement`, `flip_h`, `flip_v` must deserialize with defaults.
    let legacy_json = r#"{"rect":[1,2,4,5],"off":[0,0,0,0],"part":"xl/media/image1.png","ext":"png"}"#;
    let decoded: PortablePictureMeta = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(
        decoded.placement,
        PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::TwoCell
        }
    );
    assert!(!decoded.flip_h && !decoded.flip_v);
    assert!(decoded.valid());

    // 2. CanvasObjectsPatch roundtrip with OneCell, Absolute, TwoCell(OneCell), and flip flags.
    let mut host = Workbook::new_blank();
    let mut guest = host.clone();
    let png = Arc::new(PNG_1X1.to_vec());
    let part = sheetcore::pic_write::memory_part(&png, "png");
    let desired = vec![
        Picture {
            rect: (1, 1, 3, 4),
            off: [10_000, 20_000, 0, 0],
            placement: PicturePlacement::OneCell {
                width_emu: 1_905_000,
                height_emu: 952_500,
            },
            part: part.clone(),
            data: Some(png.clone()),
            ext: "png".into(),
            name: "OneCellSync".into(),
            flip_h: true,
            flip_v: false,
            ..Default::default()
        },
        Picture {
            rect: (0, 0, 2, 2),
            off: [0; 4],
            placement: PicturePlacement::Absolute {
                x_emu: 95_250,
                y_emu: 190_500,
                width_emu: 952_500,
                height_emu: 476_250,
            },
            part,
            data: Some(png),
            ext: "png".into(),
            name: "AbsSync".into(),
            flip_h: false,
            flip_v: true,
            ..Default::default()
        },
    ];
    let patch = CanvasObjectsPatch::prepare_pictures(&host, 0, &desired, Vec::new(), "insert pics")
        .expect("prepare pictures patch");
    let wire = serde_json::to_string(&patch).unwrap();
    let patch_rt: CanvasObjectsPatch = serde_json::from_str(&wire).unwrap();
    assert!(patch_rt.wire_valid());

    let committed = patch_rt.canonical_forward(&host).expect("canonical forward");
    assert!(committed.apply_committed(&mut host, true), "apply host");
    assert!(committed.apply_committed(&mut guest, true), "apply guest");
    assert_eq!(host.sheets[0].pictures.len(), 2);
    assert_eq!(guest.sheets[0].pictures[0].placement, desired[0].placement);
    assert_eq!(guest.sheets[0].pictures[0].flip_h, true);
    assert_eq!(guest.sheets[0].pictures[1].placement, desired[1].placement);
    assert_eq!(guest.sheets[0].pictures[1].flip_v, true);

    // Undo & redo on guest
    assert!(committed.apply_committed(&mut guest, false), "undo guest");
    assert!(guest.sheets[0].pictures.is_empty());
    assert!(committed.apply_committed(&mut guest, true), "redo guest");
    assert_eq!(guest.sheets[0].pictures[0].placement, desired[0].placement);
    assert_eq!(guest.sheets[0].pictures[1].placement, desired[1].placement);

    // 3. AxisStructuralPatch undo restores TwoCell(OneCell) exact rect/off/placement after interior insert.
    let mut wb = Workbook::new_blank();
    wb.sheets[0].rows.set(2, 60.0);
    let pic_before = Picture {
        rect: (1, 1, 4, 3),
        off: [0; 4],
        placement: PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::OneCell,
        },
        part: "xl/media/image1.png".into(),
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "UndoPic".into(),
        ..Default::default()
    };
    wb.sheets[0].pictures.push(pic_before.clone());
    let op = Structural::InsertRows { at: 2, n: 2 };
    let struct_patch = AxisStructuralPatch::prepare(&wb, 0, op).expect("prepare structural");
    let wire = serde_json::to_string(&struct_patch).unwrap();
    let struct_patch_rt: AxisStructuralPatch = serde_json::from_str(&wire).unwrap();
    assert!(struct_patch_rt.wire_valid());

    assert!(struct_patch_rt.apply_committed(&mut wb, true), "apply forward");
    assert_eq!(wb.sheets[0].pictures[0].placement, pic_before.placement);
    assert!(struct_patch_rt.apply_committed(&mut wb, false), "apply undo");
    assert_eq!(wb.sheets[0].pictures[0].rect, pic_before.rect);
    assert_eq!(wb.sheets[0].pictures[0].off, pic_before.off);
    assert_eq!(wb.sheets[0].pictures[0].placement, pic_before.placement);
}

#[test]
fn h4_and_c1_print_renders_exact_one_cell_absolute_and_clamped_two_cell_offsets() {
    let mut wb = Workbook::new_blank();
    let sh = &mut wb.sheets[0];
    // Row 0 = 18px, Row 1 = 120px (tall!), Row 2 = 10px (shrunk!), Row 3 = hidden (user-hidden).
    sh.rows.set(1, 120.0);
    sh.rows.set(2, 10.0);
    sh.rows.set(3, 50.0);
    sh.hidden_rows_user.insert(3);
    sh.set(
        4,
        4,
        Cell {
            value: Value::Text("end".into()),
            formula: None,
        },
    );

    let png = Arc::new(PNG_1X1.to_vec());
    // 0: OneCell at row 1, col 0 with exact 200x100 px (must NOT stretch with 120px tall row!).
    let mut p_one = Picture {
        rect: (1, 0, 1, 0),
        off: [0, 0, 0, 0],
        placement: PicturePlacement::OneCell {
            width_emu: px_to_emu(200.0),
            height_emu: px_to_emu(100.0),
        },
        part: "xl/media/one.png".into(),
        data: Some(png.clone()),
        ext: "png".into(),
        name: "OneCellPrint".into(),
        ..Default::default()
    };
    p_one.reconcile_rect_for_sheet(sh);

    // 1: Absolute at x=100px, y=50px, w=160px, h=80px.
    let mut p_abs = Picture {
        placement: PicturePlacement::Absolute {
            x_emu: px_to_emu(100.0),
            y_emu: px_to_emu(50.0),
            width_emu: px_to_emu(160.0),
            height_emu: px_to_emu(80.0),
        },
        part: "xl/media/abs.png".into(),
        data: Some(png.clone()),
        ext: "png".into(),
        name: "AbsPrint".into(),
        ..Default::default()
    };
    p_abs.reconcile_rect_for_sheet(sh);

    // 2: TwoCell spanning row 1..3 where row 3 is HIDDEN and off[3] = 50px (must clamp to 0!).
    // Visible height = row 1 (120px) + row 2 (10px) = 130px (NOT 130 + 50 = 180px!).
    let p_tc_hidden = Picture {
        rect: (1, 0, 3, 2),
        off: [0, 0, 0, px_to_emu(50.0)],
        placement: PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::TwoCell,
        },
        part: "xl/media/tc_hid.png".into(),
        data: Some(png.clone()),
        ext: "png".into(),
        name: "TwoCellHiddenEnd".into(),
        ..Default::default()
    };

    // 3: TwoCell ending in shrunk row 2 (10px) with off[3] = 40px (must clamp to 10px!).
    // Visible height = row 1 (120px) + min(40px, 10px) = 130px (NOT 120 + 40 = 160px!).
    let p_tc_shrunk = Picture {
        rect: (1, 0, 2, 2),
        off: [0, 0, 0, px_to_emu(40.0)],
        placement: PicturePlacement::TwoCell {
            edit_as: AnchorEditAs::TwoCell,
        },
        part: "xl/media/tc_shrunk.png".into(),
        data: Some(png),
        ext: "png".into(),
        name: "TwoCellShrunkEnd".into(),
        ..Default::default()
    };

    sh.pictures = vec![p_one, p_abs, p_tc_hidden, p_tc_shrunk];

    let layout = paginate(&wb.sheets[0], &wb.sheets[0].page);
    let out = page_ops_with(&wb, 0, &layout, 0, None);
    assert_eq!(out.images.len(), 4);

    // 1 px = 0.75 pt at scale=1.0
    let pt_per_px = layout.scale * 0.75;
    let (_, _, w0, h0, ..) = out.images[0];
    assert!((w0 - 200.0 * pt_per_px).abs() < 0.2, "OneCell print width: {w0}");
    assert!((h0 - 100.0 * pt_per_px).abs() < 0.2, "OneCell print height: {h0}");

    let (_, _, w1, h1, ..) = out.images[1];
    assert!((w1 - 160.0 * pt_per_px).abs() < 0.2, "Absolute print width: {w1}");
    assert!((h1 - 80.0 * pt_per_px).abs() < 0.2, "Absolute print height: {h1}");

    let (_, _, _, h2, ..) = out.images[2];
    assert!(
        (h2 - 130.0 * pt_per_px).abs() < 0.2,
        "TwoCell with hidden row 3 must clamp off[3] to 0 (expected {}, got {h2})",
        130.0 * pt_per_px
    );

    let (_, _, _, h3, ..) = out.images[3];
    assert!(
        (h3 - 130.0 * pt_per_px).abs() < 0.2,
        "TwoCell with shrunk 10px row 2 must clamp off[3] to 10px (expected {}, got {h3})",
        130.0 * pt_per_px
    );

    // Multi-page Absolute picture with stale rect=(0,0,1,1) must still paginate & render on page 2.
    let mut wb_mp = Workbook::new_blank();
    for r in 0..90 {
        wb_mp.sheets[0].set(
            r,
            0,
            Cell {
                value: Value::Number(r as f64),
                formula: None,
            },
        );
    }
    let y_row_60 = wb_mp.sheets[0].rows.pos(60);
    wb_mp.sheets[0].pictures.push(Picture {
        rect: (0, 0, 1, 1), // intentionally stale!
        off: [0; 4],
        placement: PicturePlacement::Absolute {
            x_emu: (20.0 * EMU_PER_PX) as i64,
            y_emu: (f64::from(y_row_60) * EMU_PER_PX) as i64,
            width_emu: (120.0 * EMU_PER_PX) as i64,
            height_emu: (60.0 * EMU_PER_PX) as i64,
        },
        part: "xl/media/page2_abs.png".into(),
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "AbsPage2".into(),
        ..Default::default()
    });
    let layout_mp = paginate(&wb_mp.sheets[0], &wb_mp.sheets[0].page);
    assert!(layout_mp.pages.len() >= 2);
    let out_p1 = page_ops_with(&wb_mp, 0, &layout_mp, 0, None);
    let out_p2 = page_ops_with(&wb_mp, 0, &layout_mp, 1, None);
    assert_eq!(out_p1.images.len(), 0, "Absolute picture at row 60 must NOT appear on page 1");
    assert_eq!(out_p2.images.len(), 1, "Absolute picture at row 60 must appear on page 2");
}

#[test]
fn set_bounds_px_preserves_placement_variant() {
    let cols = Axis::new(80.0);
    let rows = Axis::new(40.0);

    let mut p_one = Picture {
        placement: PicturePlacement::OneCell {
            width_emu: px_to_emu(100.0),
            height_emu: px_to_emu(50.0),
        },
        ..Default::default()
    };
    p_one.set_bounds_px(&cols, &rows, 90.0, 50.0, 290.0, 170.0);
    assert_eq!(
        p_one.placement,
        PicturePlacement::OneCell {
            width_emu: px_to_emu(200.0),
            height_emu: px_to_emu(120.0),
        }
    );
    assert_eq!((p_one.rect.0, p_one.rect.1), (1, 1));
    let (x0, y0, x1, y1) = p_one.bounds_px(&cols, &rows);
    assert!((x0 - 90.0).abs() < 0.05 && (y0 - 50.0).abs() < 0.05);
    assert!((x1 - 290.0).abs() < 0.05 && (y1 - 170.0).abs() < 0.05);

    let mut p_abs = Picture {
        placement: PicturePlacement::Absolute {
            x_emu: 0,
            y_emu: 0,
            width_emu: px_to_emu(100.0),
            height_emu: px_to_emu(50.0),
        },
        ..Default::default()
    };
    p_abs.set_bounds_px(&cols, &rows, 120.0, 60.0, 300.0, 150.0);
    assert_eq!(
        p_abs.placement,
        PicturePlacement::Absolute {
            x_emu: px_to_emu(120.0),
            y_emu: px_to_emu(60.0),
            width_emu: px_to_emu(180.0),
            height_emu: px_to_emu(90.0),
        }
    );
    assert_eq!(p_abs.rect, (1, 1, 3, 3));
}

fn minimal_jpeg_bytes(w: u16, h: u16) -> Vec<u8> {
    // Minimal JPEG header containing SOI + SOF0(w x h, 3 components) + EOI,
    // which `image_embed::make` passes through as DCTDecode (`baked_crop = false`).
    let mut b = vec![0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08];
    b.extend_from_slice(&h.to_be_bytes());
    b.extend_from_slice(&w.to_be_bytes());
    b.push(3); // 3 color components
    for id in 1..=3u8 {
        b.extend_from_slice(&[id, 0x11, 0x00]);
    }
    b.extend_from_slice(&[0xFF, 0xD9]);
    b
}

#[test]
fn floating_picture_flip_propagates_to_print_ops_and_pdf_matrix() {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Text("FlipTest".into()), formula: None });

    let jpg = Arc::new(minimal_jpeg_bytes(16, 12));
    wb.sheets[0].pictures.push(Picture {
        rect: (1, 0, 3, 2),
        part: "xl/media/flip_h.png".into(),
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "FlipH".into(),
        flip_h: true,
        flip_v: false,
        ..Default::default()
    });
    wb.sheets[0].pictures.push(Picture {
        rect: (4, 0, 6, 2),
        part: "xl/media/flip_v.png".into(),
        data: Some(Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "FlipV".into(),
        flip_h: false,
        flip_v: true,
        ..Default::default()
    });
    wb.sheets[0].pictures.push(Picture {
        rect: (7, 0, 9, 2),
        part: "xl/media/flip_crop_rot.jpg".into(),
        data: Some(jpg),
        ext: "jpg".into(),
        name: "FlipCropRot".into(),
        rot_deg: 90.0,
        flip_h: true,
        flip_v: true,
        crop: [0.2, 0.1, 0.3, 0.2],
        ..Default::default()
    });

    let layout = paginate(&wb.sheets[0], &wb.sheets[0].page);
    let out = page_ops_with(&wb, 0, &layout, 0, None);
    assert_eq!(out.images.len(), 3);
    assert_eq!(out.image_transforms.len(), 3);
    assert!(out.image_transforms[0].flip_h && !out.image_transforms[0].flip_v);
    assert!(!out.image_transforms[1].flip_h && out.image_transforms[1].flip_v);
    assert!(out.image_transforms[2].flip_h && out.image_transforms[2].flip_v);
    assert!((out.image_transforms[2].rot_deg - 90.0).abs() < 0.01);

    // Verify exact PDF cm matrices emitted by `Page::image_transformed` for flipH, flipV,
    // and combined crop + flipH + flipV + 90-deg CW rotation.
    let mut page = sheetcore::pdf::Page::new(595.0, 842.0);
    page.image_transformed("ImH", 10.0, 20.0, 100.0, 50.0, None, 0.0, true, false);
    page.image_transformed("ImV", 10.0, 20.0, 100.0, 50.0, None, 0.0, false, true);
    page.image_transformed(
        "ImCropRot",
        10.0,
        20.0,
        100.0,
        70.0,
        Some([0.2, 0.1, 0.3, 0.2]),
        90.0,
        true,
        true,
    );
    assert!(
        page.ops.contains("q -100.0000 0.0000 0.0000 50.0000 110.00 20.00 cm /ImH Do Q"),
        "flip_h must mirror X in PDF cm matrix: {}",
        page.ops
    );
    assert!(
        page.ops.contains("q 100.0000 0.0000 0.0000 -50.0000 10.00 70.00 cm /ImV Do Q"),
        "flip_v must mirror Y in PDF cm matrix: {}",
        page.ops
    );
    // For crop [0.2, 0.1, 0.3, 0.2]: u0=0.2, u1=0.7 -> full_w=200, ox=0.7*200=140;
    // v0=0.1, v1=0.8 -> full_h=100, oy=(1-0.1)*100=90. Both scales must be negative.
    assert!(
        page.ops.contains("0 0 100.00 70.00 re W n -200.00 0 0 -100.00 140.00 90.00 cm /ImCropRot Do Q"),
        "cropped JPEG + flip_h + flip_v + rot90 must emit negative inner scales: {}",
        page.ops
    );

    // End-to-end PDF export through `print::export_pdf` must emit flipped cm matrices for all 3 pictures.
    let dir = tempfile::tempdir().unwrap();
    let pdf_path = dir.path().join("flipped.pdf");
    let font = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    sheetcore::print::export_pdf(&wb, 0, &pdf_path, &font).expect("export pdf with flipped pictures");
    let pdf_bytes = std::fs::read(&pdf_path).unwrap();
    let pdf_text = String::from_utf8_lossy(&pdf_bytes);
    assert!(pdf_text.contains("/Subtype /Image"));
    assert!(
        pdf_text.lines().any(|l| l.starts_with("q -") && l.contains(" 0.0000 0.0000 ") && l.contains(" cm /Im") && l.ends_with(" Do Q")),
        "exported PDF must contain flip_h cm matrix"
    );
    assert!(
        pdf_text.lines().any(|l| l.starts_with("q ") && l.contains(" 0.0000 0.0000 -") && l.contains(" cm /Im") && l.ends_with(" Do Q")),
        "exported PDF must contain flip_v cm matrix"
    );
    assert!(
        pdf_text.lines().any(|l| l.contains(" re W n -") && l.contains(" 0 0 -") && l.contains(" cm /Im") && l.ends_with(" Do Q")),
        "exported PDF must contain cropped+flipped+rotated JPEG cm matrix"
    );
}

/// [`minimal_jpeg_bytes`] with an EXIF orientation, in either byte order.
fn oriented_jpeg_bytes(orientation: u8, big_endian: bool) -> Vec<u8> {
    let mut tiff = Vec::new();
    let (u16_bytes, u32_bytes): (fn(u16) -> [u8; 2], fn(u32) -> [u8; 4]) = if big_endian {
        tiff.extend_from_slice(b"MM");
        (u16::to_be_bytes, u32::to_be_bytes)
    } else {
        tiff.extend_from_slice(b"II");
        (u16::to_le_bytes, u32::to_le_bytes)
    };
    tiff.extend(u16_bytes(42));
    tiff.extend(u32_bytes(8));
    tiff.extend(u16_bytes(2));
    // The camera model comes before the orientation.
    for (tag, kind, count, value) in [(0x0110, 2, 1, 0), (0x0112, 3, 1, u16::from(orientation))] {
        tiff.extend(u16_bytes(tag));
        tiff.extend(u16_bytes(kind));
        tiff.extend(u32_bytes(count));
        tiff.extend(u16_bytes(value));
        tiff.extend([0, 0]);
    }
    tiff.extend(u32_bytes(0));

    let jpeg = minimal_jpeg_bytes(24, 12);
    let mut out = jpeg[..2].to_vec();
    out.extend([0xFF, 0xE0, 0, 4, 0, 0]);
    out.extend([0xFF, 0xE1]);
    out.extend(((tiff.len() + 8) as u16).to_be_bytes());
    out.extend(b"Exif\0\0");
    out.extend(tiff);
    out.extend(&jpeg[2..]);
    out
}

/// Where the `cm` operators before the image put a point of its unit square.
fn place(op: &str, x: f32, y: f32) -> (f32, f32) {
    let words: Vec<&str> = op.split_whitespace().collect();
    let mut at = (x, y);
    for end in (0..words.len()).rev().filter(|&i| words[i] == "cm") {
        let m: Vec<f32> = words[end - 6..end].iter().map(|w| w.parse().unwrap()).collect();
        at = (m[0] * at.0 + m[2] * at.1 + m[4], m[1] * at.0 + m[3] * at.1 + m[5]);
    }
    at
}

#[test]
fn exif_orientation_is_read_in_both_byte_orders_and_damaged_files_have_none() {
    use sheetcore::image_embed::exif_orientation;
    for big_endian in [false, true] {
        for orientation in 1..=8 {
            assert_eq!(exif_orientation(&oriented_jpeg_bytes(orientation, big_endian)), orientation);
        }
        for wrong in [0, 9] {
            assert_eq!(exif_orientation(&oriented_jpeg_bytes(wrong, big_endian)), 1);
        }
        let whole = oriented_jpeg_bytes(6, big_endian);
        for len in 0..whole.len() {
            assert!(matches!(exif_orientation(&whole[..len]), 1 | 6));
        }
    }
    assert_eq!(exif_orientation(&minimal_jpeg_bytes(24, 12)), 1);
    assert_eq!(exif_orientation(PNG_1X1), 1);
}

#[test]
fn pdf_turns_photos_upright_by_their_exif_orientation() {
    // The corner of the upright photo, from its top left, that shows the first stored pixel.
    let first_pixel_at = [(0, 0), (1, 0), (1, 1), (0, 1), (0, 0), (1, 0), (1, 1), (0, 1)];
    // The one that shows the last pixel of the first stored row.
    let row_end_at = [(1, 0), (0, 0), (0, 1), (1, 1), (0, 1), (1, 1), (1, 0), (0, 0)];
    for orientation in 1..=8u8 {
        let mut page = sheetcore::pdf::Page::new(595.0, 842.0);
        page.image_oriented("Im", 10.0, 20.0, 60.0, 120.0, None, 0.0, false, false, orientation);
        let corner = |(right, down): (i32, i32)| (10.0 + 60.0 * right as f32, 140.0 - 120.0 * down as f32);
        let i = usize::from(orientation - 1);
        assert_eq!(place(&page.ops, 0.0, 1.0), corner(first_pixel_at[i]), "{orientation}: {}", page.ops);
        assert_eq!(place(&page.ops, 1.0, 1.0), corner(row_end_at[i]), "{orientation}: {}", page.ops);
    }
}

/// The anchor WPS writes for a picture, around `[col, colOff, row, rowOff]` from and to.
fn wps_anchor(from: [i64; 4], to: [i64; 4], xfrm: &str, crop: &str, more: &str) -> String {
    let point = |[c, dx, r, dy]: [i64; 4]| {
        format!("<xdr:col>{c}</xdr:col><xdr:colOff>{dx}</xdr:colOff><xdr:row>{r}</xdr:row><xdr:rowOff>{dy}</xdr:rowOff>")
    };
    format!(
        r#"<xdr:twoCellAnchor editAs="oneCell"><xdr:from>{}</xdr:from><xdr:to>{}</xdr:to><xdr:pic><xdr:nvPicPr><xdr:cNvPr id="2" name="图片 1" descr="p6"/><xdr:cNvPicPr><a:picLocks noChangeAspect="1"/></xdr:cNvPicPr></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="rId1"/>{crop}<a:stretch><a:fillRect/></a:stretch></xdr:blipFill><xdr:spPr>{xfrm}<a:prstGeom prst="rect"><a:avLst/></a:prstGeom>{more}</xdr:spPr></xdr:pic><xdr:clientData/></xdr:twoCellAnchor>"#,
        point(from),
        point(to),
    )
}

/// The box WPS gives a 180 by 90 point phone photo, standing.
const WPS_FROM: [i64; 4] = [1, 139700, 2, 0];
const WPS_TO: [i64; 4] = [2, 596900, 15, 57150];
const WPS_FRAME: &str = r#"<a:off x="254000" y="571500"/><a:ext cx="2286000" cy="1143000"/>"#;

/// A saved workbook with one picture of this photo, whose anchor is then replaced.
fn photo_book(path: &Path, orientation: u8, anchor: &str) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(phone_photo(orientation));
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();
    let drawing = find_drawing_part(path);
    let xml = read_part_str(path, &drawing);
    let (start, end) = (xml.find("<xdr:twoCellAnchor").unwrap(), xml.find("</xdr:wsDr>").unwrap());
    let rid = xml.split("r:embed=\"").nth(1).unwrap().split('"').next().unwrap();
    let body = format!("{}{}{}", &xml[..start], anchor.replace("rId1", rid), &xml[end..]);

    let source = std::fs::read(path).unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(source)).unwrap();
    let mut out = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i).unwrap();
        let name = entry.name().unwrap().into_owned();
        out.start_file(&name, zip::write::SimpleFileOptions::default()).unwrap();
        if name == drawing {
            out.write_all(body.as_bytes()).unwrap();
        } else {
            std::io::copy(&mut entry, &mut out).unwrap();
        }
    }
    out.finish().unwrap();
}

fn phone_photo(orientation: u8) -> Picture {
    let photo = Arc::new(oriented_jpeg_bytes(orientation, true));
    Picture {
        rect: (2, 1, 15, 2),
        off: [139700, 0, 596900, 57150],
        part: sheetcore::pic_write::memory_part(&photo, "jpeg"),
        data: Some(photo),
        ext: "jpeg".into(),
        name: "图片 1".into(),
        ..Default::default()
    }
}

/// A blank workbook with the row height that it has after saving and loading.
fn settled_blank() -> Workbook {
    static AXES: std::sync::OnceLock<(Axis, Axis)> = std::sync::OnceLock::new();
    let (cols, rows) = AXES.get_or_init(|| {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blank.xlsx");
        sheetcore::xlsx::save_atomic(&path, &Workbook::new_blank()).unwrap();
        let sheet = sheetcore::xlsx::load(&path).unwrap().sheets.remove(0);
        (sheet.cols, sheet.rows)
    });
    let mut wb = Workbook::new_blank();
    (wb.sheets[0].cols, wb.sheets[0].rows) = (cols.clone(), rows.clone());
    wb
}

fn looks(pic: &Picture) -> (f32, bool, bool, [f32; 4]) {
    (pic.rot_deg, pic.flip_h, pic.flip_v, pic.crop.map(|side| (side * 1000.0).round() / 1000.0))
}

/// `<a:xfrm ...>` with its frame, as the file has it.
fn saved_xfrm(path: &Path) -> String {
    let xml = read_part_str(path, &find_drawing_part(path));
    let start = xml.find("<a:xfrm").unwrap();
    xml[start..xml.find("</a:xfrm>").unwrap()].to_owned()
}

#[test]
fn photos_from_wps_are_turned_only_once_and_saved_back_as_they_were() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wps.xlsx");
    for (orientation, rot) in [(3, 10_800_000), (6, 5_400_000), (8, 16_200_000)] {
        let xfrm = format!(r#"<a:xfrm rot="{rot}">{WPS_FRAME}</a:xfrm>"#);
        let border = r#"<a:ln w="12700"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></a:ln>"#;
        photo_book(&path, orientation, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, "", border));

        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        let pic = wb.sheets[0].pictures[0].clone();
        assert_eq!(looks(&pic), (0.0, false, false, [0.0; 4]), "orientation {orientation}");
        assert_eq!((pic.rect, pic.off), ((2, 1, 15, 2), [139700, 0, 596900, 57150]));

        // Saving another picture of the sheet, and moving this one, keep what WPS wrote.
        wb.sheets[0].pictures.push(Picture { rect: (40, 1, 44, 2), off: [0; 4], ..phone_photo(1) });
        wb.sheets[0].pictures[0].rect = (3, 1, 16, 2);
        wb.sheets[0].pictures_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let xml = read_part_str(&path, &find_drawing_part(&path));
        assert!(xml.contains(&xfrm) && xml.contains(border) && xml.contains(r#"descr="p6""#), "{xml}");
        assert_eq!(xml.matches(" rot=").count(), 1, "the plain photo gets none: {xml}");
        let back = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(looks(&back.sheets[0].pictures[0]), looks(&pic));
        assert_eq!(back.sheets[0].pictures[0].rect, (3, 1, 16, 2));
    }
    // Turned on by the user in WPS, from standing.
    let xfrm = format!(r#"<a:xfrm rot="7200000">{WPS_FRAME}</a:xfrm>"#);
    photo_book(&path, 6, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, "", ""));
    assert_eq!(looks(&sheetcore::xlsx::load(&path).unwrap().sheets[0].pictures[0]).0, 30.0);
    // Without the tag the rotation is all there is.
    let xfrm = format!(r#"<a:xfrm rot="5400000">{WPS_FRAME}</a:xfrm>"#);
    photo_book(&path, 1, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, "", ""));
    assert_eq!(looks(&sheetcore::xlsx::load(&path).unwrap().sheets[0].pictures[0]).0, 90.0);
}

#[test]
fn photos_inserted_here_are_saved_with_the_turn_wps_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("own.xlsx");
    let save = |pic: Picture| {
        let _ = std::fs::remove_file(&path);
        let mut wb = settled_blank();
        wb.sheets[0].pictures.push(pic.clone());
        wb.sheets[0].pictures_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let back = sheetcore::xlsx::load(&path).unwrap().sheets[0].pictures[0].clone();
        assert_eq!(looks(&back), looks(&pic), "{}", saved_xfrm(&path));
        assert_eq!(back.placement, pic.placement);
        if matches!(pic.placement, PicturePlacement::TwoCell { .. }) {
            assert!(same_place(&back, &pic), "{back:?}, not {pic:?}");
        }
        saved_xfrm(&path)
    };
    // The box of the standing photo on this sheet, and the frame of its stored pixels in it.
    let standing = {
        let sheet = &settled_blank().sheets[0];
        let (x0, y0, x1, y1) = phone_photo(6).bounds_px(&sheet.cols, &sheet.rows);
        [x0, y0, x1 - x0, y1 - y0].map(px_to_emu)
    };
    let frame = |xfrm: &str| {
        let number = |key: &str| -> i64 {
            let rest = xfrm.split(&format!(" {key}=\"")).nth(1).unwrap();
            rest.split('"').next().unwrap().parse().unwrap()
        };
        ["x", "y", "cx", "cy"].map(number)
    };
    let [x, y, w, h] = standing;
    let near = |a: [i64; 4], b: [i64; 4]| a.iter().zip(&b).all(|(a, b)| (a - b).abs() <= 20);
    for (orientation, attrs, across) in [
        (2, r#"rot="0" flipH="1""#, false),
        (3, r#"rot="10800000""#, false),
        (4, r#"rot="10800000" flipH="1""#, false),
        (5, r#"rot="16200000" flipH="1""#, true),
        (6, r#"rot="5400000""#, true),
        (7, r#"rot="5400000" flipH="1""#, true),
        (8, r#"rot="16200000""#, true),
    ] {
        let xfrm = save(phone_photo(orientation));
        assert!(xfrm.starts_with(&format!("<a:xfrm {attrs}>")), "orientation {orientation}: {xfrm}");
        let want = if across { [x + (w - h) / 2, y + (h - w) / 2, h, w] } else { standing };
        assert!(near(frame(&xfrm), want), "orientation {orientation}: {xfrm}, not {want:?}");
    }
    // A picture without the tag is written as before.
    assert_eq!(save(phone_photo(1)), r#"<a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/>"#);

    // Turned, cropped and flipped by the user, in every kind of anchor.
    let (width_emu, height_emu) = (1_143_000, 2_286_000);
    for placement in [
        PicturePlacement::default(),
        PicturePlacement::OneCell { width_emu, height_emu },
        PicturePlacement::Absolute { x_emu: 1_500_000, y_emu: 1_000_000, width_emu, height_emu },
    ] {
        for orientation in 1..=8 {
            for rot_deg in [0.0, 30.0, 90.0, 180.0, 270.0] {
                for (flip_h, flip_v) in [(false, false), (true, false), (false, true)] {
                    let mut pic = Picture {
                        placement,
                        rot_deg,
                        flip_h,
                        flip_v,
                        crop: [0.1, 0.2, 0.3, 0.4],
                        ..phone_photo(orientation)
                    };
                    pic.reconcile_rect_for_sheet(&settled_blank().sheets[0]);
                    save(pic);
                }
            }
        }
    }
}

#[test]
fn photos_saved_by_older_versions_stay_upright_and_get_the_turn_on_the_next_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.xlsx");
    let old_frame = r#"<a:off x="0" y="0"/><a:ext cx="0" cy="0"/>"#;
    for (rot, turned, saved) in [("", 0.0, "5400000"), (r#" rot="5400000""#, 90.0, "10800000")] {
        let xfrm = format!("<a:xfrm{rot}>{old_frame}</a:xfrm>");
        photo_book(&path, 6, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, "", ""));
        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(looks(&wb.sheets[0].pictures[0]).0, turned);
        wb.sheets[0].pictures_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        assert!(saved_xfrm(&path).contains(&format!(r#" rot="{saved}""#)), "{}", saved_xfrm(&path));
        let back = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(back.sheets[0].pictures.len(), 1);
        assert_eq!(back.sheets[0].pictures[0], wb.sheets[0].pictures[0]);
    }
    // Other programs that write no rotation: shown standing as before, and left alone.
    let xfrm = format!("<a:xfrm>{WPS_FRAME}</a:xfrm>");
    photo_book(&path, 6, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, "", ""));
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(looks(&wb.sheets[0].pictures[0]).0, 0.0);
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    assert!(read_part_str(&path, &find_drawing_part(&path)).contains(&xfrm));
}

#[test]
fn exported_pdf_shows_phone_photos_upright_however_the_turn_is_stored() {
    let dir = tempfile::tempdir().unwrap();
    let book = dir.path().join("wps.xlsx");
    // WPS writes the turn into the rotation and crops the stored pixels.
    let xfrm = format!(r#"<a:xfrm rot="5400000">{WPS_FRAME}</a:xfrm>"#);
    let from_wps = |crop: &str| {
        photo_book(&book, 6, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, crop, ""));
        sheetcore::xlsx::load(&book).unwrap().sheets[0].pictures[0].clone()
    };
    let mut wb = Workbook::new_blank();
    let mut add = |row: u32, pic: Picture| {
        wb.sheets[0].pictures.push(Picture {
            rect: (row, 0, row + 6, 1),
            off: [0; 4],
            data: phone_photo(6).data,
            ..pic
        });
    };
    add(1, phone_photo(6));
    add(10, from_wps(""));
    add(20, from_wps(r#"<a:srcRect l="50000"/>"#));
    add(30, Picture { crop: [0.0, 0.5, 0.0, 0.0], ..phone_photo(6) });
    // The same photo again, on a later page.
    add(130, phone_photo(6));

    let path = dir.path().join("photos.pdf");
    let font = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../assets/fonts/subset/NotoSansSC-Regular.subset.ttf");
    sheetcore::print::export_pdf(&wb, 0, &path, &font).unwrap();
    let pdf = std::fs::read(&path).unwrap();
    let text = String::from_utf8_lossy(&pdf);
    let ops: Vec<&str> = text.lines().filter(|l| l.starts_with("q ") && l.ends_with(" Do Q")).collect();
    assert_eq!(ops.len(), 5, "{ops:?}");
    // Without the vertical position, which differs by the row.
    let size = |op: &str| {
        let (a, b, c) = (place(op, 0.0, 0.0), place(op, 1.0, 0.0), place(op, 0.0, 1.0));
        [b.0 - a.0, b.1 - a.1, c.0 - a.0, c.1 - a.1].map(|v| (v * 10.0).round())
    };
    let upright = size(ops[0]);
    // The start of a stored row is at the top, the first stored row on the right.
    assert!(upright[1] < 0.0 && upright[2] > 0.0 && upright[0] == 0.0 && upright[3] == 0.0, "{upright:?}");
    assert_eq!(size(ops[1]), upright, "turned once, not twice");
    assert_eq!(size(ops[4]), upright, "{ops:?}");
    // The left half of the stored pixels is the top half of the photo.
    assert_eq!(size(ops[2]), size(ops[3]), "{ops:?}");
    assert_eq!(size(ops[2])[1], upright[1] * 2.0);
    // One for each crop, whichever program made it.
    assert_eq!(text.matches("/Subtype /Image").count(), 2);
}

#[test]
fn a_turn_stored_as_rotation_moves_the_crop_and_flips_with_the_photo() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cropped.xlsx");
    let crop = r#"<a:srcRect l="10000" t="20000" r="30000" b="40000"/>"#;
    // Stored left, top, right and bottom end up on these sides of the upright photo.
    for (orientation, rot, crop_shown, flip_h) in [
        (3, 180, [0.3, 0.4, 0.1, 0.2], true),
        (6, 90, [0.4, 0.1, 0.2, 0.3], false),
        (8, 270, [0.2, 0.3, 0.4, 0.1], false),
    ] {
        let xfrm = format!(r#"<a:xfrm rot="{}" flipH="1">{WPS_FRAME}</a:xfrm>"#, rot * 60_000);
        photo_book(&path, orientation, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, crop, ""));
        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(looks(&wb.sheets[0].pictures[0]), (0.0, flip_h, !flip_h, crop_shown));

        // Written anew after a turn by the user, the crop is that of the stored pixels again.
        wb.sheets[0].pictures[0].rot_deg = 180.0;
        wb.sheets[0].pictures_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        let xml = read_part_str(&path, &find_drawing_part(&path));
        assert!(xml.contains(crop) && xml.contains(r#" flipH="1">"#), "{xml}");
        assert!(xml.contains(&format!(r#" rot="{}""#, (rot + 180) % 360 * 60_000)), "{xml}");
        let back = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(looks(&back.sheets[0].pictures[0]), (180.0, flip_h, !flip_h, crop_shown));
    }
}

const RED_BORDER: &str =
    r#"<a:ln w="12700"><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></a:ln>"#;

/// Left, top, width and height on the sheet, in EMU.
fn frame_of(wb: &Workbook, i: usize) -> [i64; 4] {
    let sheet = &wb.sheets[0];
    let (x0, y0, x1, y1) = sheet.pictures[i].bounds_px(&sheet.cols, &sheet.rows);
    [x0, y0, x1 - x0, y1 - y0].map(px_to_emu)
}

/// The box around the same middle with the sides swapped.
fn across([x, y, w, h]: [i64; 4]) -> [i64; 4] {
    [x + (w - h) / 2, y + (h - w) / 2, h, w]
}

fn close(a: [i64; 4], b: [i64; 4]) -> bool {
    a.iter().zip(&b).all(|(a, b)| (a - b).abs() <= 40)
}

/// `<from>` and `<to>` of the first anchor: col, colOff, row, rowOff.
fn saved_points(xml: &str) -> [i64; 8] {
    let numbers: Vec<i64> = ["<xdr:from>", "<xdr:to>"]
        .iter()
        .flat_map(|tag| {
            let body = xml.split(tag).nth(1).unwrap().split("</xdr:rowOff>").next().unwrap();
            body.split('>').filter_map(|s| s.split('<').next().unwrap().parse().ok()).collect::<Vec<_>>()
        })
        .collect();
    numbers.try_into().unwrap()
}

fn save_and_load(path: &Path, wb: &Workbook) -> (Workbook, String) {
    sheetcore::xlsx::save_atomic(path, wb).unwrap();
    (sheetcore::xlsx::load(path).unwrap(), read_part_str(path, &find_drawing_part(path)))
}

fn same_place(a: &Picture, b: &Picture) -> bool {
    a.placement == b.placement
        && a.rect == b.rect
        && a.off.iter().zip(&b.off).all(|(a, b)| (a - b).abs() <= 1)
}

#[test]
fn pictures_turned_in_wps_keep_their_proportions_and_their_anchor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("wps.xlsx");
    photo_book(&path, 1, &wps_anchor(WPS_FROM, WPS_TO, "<a:xfrm/>", "", ""));
    let shown = frame_of(&sheetcore::xlsx::load(&path).unwrap(), 0);
    // What WPS writes for a picture turned this far, measured from 0 to 316 degrees.
    for (rot, lies_across) in [
        (30, false),
        (44, false),
        (45, true),
        (90, true),
        (134, true),
        (135, false),
        (180, false),
        (224, false),
        (225, true),
        (270, true),
        (314, true),
        (315, false),
    ] {
        let xfrm = format!(r#"<a:xfrm rot="{}">{WPS_FRAME}</a:xfrm>"#, rot * 60_000);
        let anchor = wps_anchor(WPS_FROM, WPS_TO, &xfrm, "", RED_BORDER);
        photo_book(&path, 1, &anchor);
        let mut wb = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(wb.sheets[0].pictures[0].rot_deg, rot as f32);
        let want = if lies_across { across(shown) } else { shown };
        assert!(close(frame_of(&wb, 0), want), "{rot}: {:?}, not {want:?}", frame_of(&wb, 0));

        // The cells under the picture are still those of the anchor.
        assert_eq!(wb.sheets[0].pictures[0].shown_cells(&wb.sheets[0]), (2, 1, 15, 2), "{rot}");

        // Saving another picture of the sheet leaves this one as WPS wrote it.
        wb.sheets[0].pictures.push(Picture { rect: (40, 1, 44, 2), off: [0; 4], ..phone_photo(1) });
        wb.sheets[0].pictures_dirty = true;
        let (back, xml) = save_and_load(&path, &wb);
        assert_eq!(saved_points(&xml), [WPS_FROM, WPS_TO].concat()[..], "{rot}");
        assert!(xml.contains(&xfrm) && xml.contains(RED_BORDER), "{xml}");
        assert_eq!(back.sheets[0].pictures[0], wb.sheets[0].pictures[0]);

        // So does moving it, other than the place.
        let mut wb = back;
        wb.sheets[0].pictures[0].rect.0 += 3;
        wb.sheets[0].pictures[0].rect.2 += 3;
        wb.sheets[0].pictures_dirty = true;
        let (back, xml) = save_and_load(&path, &wb);
        let (mut from, mut to) = (WPS_FROM, WPS_TO);
        (from[2], to[2]) = (from[2] + 3, to[2] + 3);
        let moved = [from, to].concat();
        assert!(saved_points(&xml).iter().zip(&moved).all(|(a, b)| (a - b).abs() <= 1), "{rot}: {xml}");
        assert!(xml.contains(&xfrm) && xml.contains(RED_BORDER), "{xml}");
        assert!(same_place(&back.sheets[0].pictures[0], &wb.sheets[0].pictures[0]), "{rot}");

        // And so does deleting it, saving, and taking that back.
        let mut wb = back;
        let gone = Picture { data: phone_photo(1).data, ..wb.sheets[0].pictures.remove(0) };
        wb.sheets[0].pictures_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
        wb.sheets[0].pictures.insert(0, gone);
        wb.sheets[0].pictures_dirty = true;
        let (back, xml) = save_and_load(&path, &wb);
        assert!(xml.contains(&xfrm) && xml.contains(RED_BORDER), "{rot}: {xml}");
        assert!(same_place(&back.sheets[0].pictures[0], &wb.sheets[0].pictures[0]), "{rot}");
    }

    // A photo that stands by its EXIF orientation, laid down again in WPS.
    let xfrm = r#"<a:xfrm rot="0"><a:off x="0" y="0"/><a:ext cx="1143000" cy="2286000"/></a:xfrm>"#;
    photo_book(&path, 6, &wps_anchor(WPS_FROM, WPS_TO, xfrm, "", ""));
    let wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(looks(&wb.sheets[0].pictures[0]).0, 270.0);
    assert!(close(frame_of(&wb, 0), across(shown)));
}

#[test]
fn turned_pictures_at_the_edge_and_in_hidden_rows_stay_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("edge.xlsx");
    let xfrm = format!(r#"<a:xfrm rot="5400000">{WPS_FRAME}</a:xfrm>"#);
    // In the corner. The frame of the wide picture, before it was turned, starts left of the sheet.
    let (from, to) = ([0, 0, 0, 0], [1, 457200, 13, 57150]);
    photo_book(&path, 1, &wps_anchor(from, to, &xfrm, "", ""));
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    let [x, y, w, h] = frame_of(&wb, 0);
    assert!(x < -500_000 && y > 500_000 && w > h, "{:?}", [x, y, w, h]);
    let [shown_x, shown_y, shown_w, shown_h] = across([x, y, w, h]);
    assert!(shown_x.abs() <= 40 && shown_y.abs() <= 40 && shown_w < shown_h);
    assert_eq!(wb.sheets[0].pictures[0].shown_cells(&wb.sheets[0]).0, 0);
    wb.sheets[0].pictures_dirty = true;
    let (back, xml) = save_and_load(&path, &wb);
    assert_eq!(saved_points(&xml), [from, to].concat()[..]);
    assert_eq!(back.sheets[0].pictures[0], wb.sheets[0].pictures[0]);

    // The PDF has it in the corner as well, not squashed.
    let layout = paginate(&wb.sheets[0], &wb.sheets[0].page);
    wb.sheets[0].pictures[0].data = phone_photo(1).data;
    let turned = page_ops_with(&wb, 0, &layout, 0, None).images[0].clone();
    assert!((turned.2 / turned.3 - w as f32 / h as f32).abs() < 0.01, "{} by {}", turned.2, turned.3);

    // One turned here can lie partly off the sheet, which no file can say. It moves in whole.
    let mut wb = settled_blank();
    wb.sheets[0].pictures.push(Picture {
        placement: PicturePlacement::OneCell { width_emu: 1_143_000, height_emu: 2_286_000 },
        rect: (30, 0, 30, 0),
        off: [0; 4],
        rot_deg: 90.0,
        ..phone_photo(1)
    });
    wb.sheets[0].pictures_dirty = true;
    let other = dir.path().join("own.xlsx");
    let (back, xml) = save_and_load(&other, &wb);
    assert!(xml.contains(r#"<xdr:ext cx="2286000" cy="1143000"/>"#), "{xml}");
    assert_eq!(back.sheets[0].pictures[0].placement, wb.sheets[0].pictures[0].placement);
    assert!((frame_of(&back, 0)[0] - 571_500).abs() <= 40);

    // All its rows hidden, as by a filter: the anchor stays, and showing them brings it back.
    photo_book(&path, 1, &wps_anchor(WPS_FROM, WPS_TO, &xfrm, "", ""));
    let frame = frame_of(&sheetcore::xlsx::load(&path).unwrap(), 0);
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    wb.sheets[0].hidden_rows_user = (0..30).collect();
    wb.sheets[0].layout_dirty = true;
    wb.sheets[0].pictures_dirty = true;
    let (mut back, xml) = save_and_load(&path, &wb);
    assert!(!back.sheets[0].hidden_rows_user.is_empty());
    assert_eq!(saved_points(&xml), [WPS_FROM, WPS_TO].concat()[..]);
    back.sheets[0].hidden_rows_user = Default::default();
    assert_eq!(frame_of(&back, 0), frame);
}

#[test]
fn pictures_turned_here_are_saved_with_the_box_wps_expects() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("own.xlsx");
    let (width_emu, height_emu) = (2_286_000, 1_143_000);
    for placement in [
        PicturePlacement::default(),
        PicturePlacement::OneCell { width_emu, height_emu },
        PicturePlacement::Absolute { x_emu: 2_000_000, y_emu: 1_500_000, width_emu, height_emu },
    ] {
        for (rot_deg, turned) in [(44.0, false), (60.0, true), (90.0, true), (180.0, false), (270.0, true)] {
            let _ = std::fs::remove_file(&path);
            let mut wb = settled_blank();
            let mut pic = Picture { rect: (20, 4, 20, 4), placement, rot_deg, ..phone_photo(1) };
            let sheet = &wb.sheets[0];
            let [x, y, w, h] = [2_000_000, 1_500_000, width_emu, height_emu].map(|v| v as f32 / 9525.0);
            pic.set_bounds_px(&sheet.cols, &sheet.rows, x, y, x + w, y + h);
            wb.sheets[0].pictures.push(pic);
            wb.sheets[0].pictures_dirty = true;
            let frame = frame_of(&wb, 0);
            let shown = if turned { across(frame) } else { frame };
            let (back, xml) = save_and_load(&path, &wb);
            assert_eq!(back.sheets[0].pictures[0].rot_deg, rot_deg);
            assert!(same_place(&back.sheets[0].pictures[0], &wb.sheets[0].pictures[0]), "{xml}");

            // The box that other programs read.
            let own = wb.sheets[0].pictures[0].clone();
            let plain = xml.replace(&format!(r#" rot="{}""#, (rot_deg * 60_000.0) as i64), "");
            let start = plain.find("<xdr:twoCellAnchor").or(plain.find("<xdr:oneCellAnchor")).or(plain.find("<xdr:absoluteAnchor")).unwrap();
            photo_book(&path, 1, &plain[start..plain.find("</xdr:wsDr>").unwrap()]);
            let read = sheetcore::xlsx::load(&path).unwrap();
            assert!(close(frame_of(&read, 0), shown), "{own:?}: {xml}");
            // Neither program takes it for one of an older CELLAN.
            if turned {
                let size = format!(r#"<a:ext cx="{}" cy="{}"/>"#, frame[2], frame[3]);
                let near = xml.contains(&size) || matches!(placement, PicturePlacement::TwoCell { .. });
                assert!(near && !xml.contains(r#"cx="0""#), "{xml}");
            }
        }
    }
}

#[test]
fn turned_pictures_of_older_versions_get_the_box_wps_expects_on_the_next_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.xlsx");
    let xfrm = r#"<a:xfrm rot="5400000"><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></a:xfrm>"#;
    photo_book(&path, 1, &wps_anchor(WPS_FROM, WPS_TO, xfrm, "", ""));
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    let pic = wb.sheets[0].pictures[0].clone();
    assert_eq!((pic.rect, pic.off), (phone_photo(1).rect, phone_photo(1).off), "its frame as before");
    let frame = frame_of(&wb, 0);

    // Wider columns alone rewrite the box: it covers other cells than the frame.
    wb.sheets[0].cols.set(1, 150.0);
    wb.sheets[0].layout_dirty = true;
    let wider = frame_of(&wb, 0);
    assert!(wider[2] > frame[2] + 100_000);
    let (mut back, xml) = save_and_load(&path, &wb);
    assert_ne!(saved_points(&xml), [WPS_FROM, WPS_TO].concat()[..]);
    assert!(same_place(&back.sheets[0].pictures[0], &pic), "{xml}");
    assert!(close(frame_of(&back, 0), wider));

    back.sheets[0].cols.set(1, 90.0);
    back.sheets[0].layout_dirty = true;
    let narrow = frame_of(&back, 0);
    let (again, _) = save_and_load(&path, &back);
    assert!(close(frame_of(&again, 0), narrow));
}
