use sheetcore::model::{Cell, CellRef, Value, Workbook};
use sheetcore::pic::Picture;
use sheetcore::textbox::{ShapeKind, TextBox};
use std::io::Write;
use std::path::Path;

const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x08, 0xD7, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0x18, 0xDD, 0x8D, 0xB0, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

const DRAW_NS: &str = r#"xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships""#;

pub(crate) fn read_part_str(path: &Path, part: &str) -> String {
    String::from_utf8(sheetcore::fixups::read_part_file(path, part).expect(part)).unwrap()
}

fn find_drawing_part(path: &Path) -> String {
    sheetcore::fixups::parts(path)
        .into_iter()
        .find(|n| n.starts_with("xl/drawings/") && n.ends_with(".xml") && !n.contains("/_rels/"))
        .expect("drawing part must exist")
}

fn all_cnvpr_ids(xml: &str) -> Vec<u32> {
    let doc = roxmltree::Document::parse(xml).expect("valid drawing XML");
    doc.descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "cNvPr")
        .filter_map(|n| n.attribute("id").and_then(|v| v.parse::<u32>().ok()))
        .collect()
}

#[test]
fn c6_duplicate_shape_names_do_not_multiply_across_repeated_saves_and_keep_unique_cnvpr_ids() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("dup_shapes.xlsx");

    let mut wb = Workbook::new_blank();
    // Deliberately create two shapes sharing both name AND default id=2.
    wb.sheets[0].textboxes.push(TextBox {
        id: 2,
        name: "矩形 1".into(),
        kind: ShapeKind::Rect,
        from: (0, 0, 0, 0),
        to: (2, 0, 2, 0),
        text: "第一个".into(),
        ..Default::default()
    });
    wb.sheets[0].textboxes.push(TextBox {
        id: 2,
        name: "矩形 1".into(),
        kind: ShapeKind::Rect,
        from: (3, 0, 0, 0),
        to: (5, 0, 2, 0),
        text: "第二个".into(),
        ..Default::default()
    });
    wb.sheets[0].textboxes_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    // Reopen and re-save 3 times with edits; count must stay strictly 2 and IDs strictly unique.
    for round in 0..3 {
        let mut loaded = sheetcore::xlsx::load(&path).unwrap();
        assert_eq!(loaded.sheets[0].textboxes.len(), 2, "round {round} multiplied shapes");
        loaded.sheets[0].textboxes[1].text = format!("第二个-{round}");
        loaded.sheets[0].textboxes_dirty = true;
        sheetcore::xlsx::save_atomic(&path, &loaded).unwrap();

        let draw_part = find_drawing_part(&path);
        let xml = read_part_str(&path, &draw_part);
        let ids = all_cnvpr_ids(&xml);
        assert_eq!(ids.len(), 2, "round {round} expected 2 cNvPr ids: {ids:?}");
        assert_ne!(ids[0], ids[1], "round {round} duplicate cNvPr/@id: {ids:?}");
    }
}

#[test]
fn c6_textbox_apply_never_collides_cnvpr_id_with_existing_picture_or_chart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pic_and_tb_id.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(Picture {
        rect: (0, 0, 2, 2),
        part: sheetcore::pic_write::memory_part(PNG_1X1, "png"),
        data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "图片 1".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    // Confirm picture occupies cNvPr id="2".
    let draw_part = find_drawing_part(&path);
    let initial_ids = all_cnvpr_ids(&read_part_str(&path, &draw_part));
    assert_eq!(initial_ids, vec![2]);

    // Now add a textbox with colliding default id=2 and save.
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    loaded.sheets[0].textboxes.push(TextBox {
        id: 2,
        name: "文本框 1".into(),
        text: "不冲突".into(),
        ..Default::default()
    });
    loaded.sheets[0].textboxes_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &loaded).unwrap();

    let xml = read_part_str(&path, &draw_part);
    let ids = all_cnvpr_ids(&xml);
    assert_eq!(ids.len(), 2, "expected picture + textbox ids: {ids:?}");
    let unique: std::collections::HashSet<u32> = ids.iter().copied().collect();
    assert_eq!(unique.len(), 2, "cNvPr/@id collided with picture: {ids:?}");
}

#[test]
fn h12_grouped_shape_containing_picture_survives_load_shift_and_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grp_with_pic.xlsx");

    // Start from a valid workbook with one standalone picture.
    let mut wb = Workbook::new_blank();
    wb.sheets[0].pictures.push(Picture {
        rect: (0, 0, 2, 2),
        part: sheetcore::pic_write::memory_part(PNG_1X1, "png"),
        data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "独立图".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    let draw_part = find_drawing_part(&path);
    let draw_rels = format!(
        "{}/_rels/{}.rels",
        draw_part.rsplit_once('/').unwrap().0,
        draw_part.rsplit_once('/').unwrap().1
    );

    // Inject a second media part for the grouped picture + a third for AlternateContent fallback.
    let mut grp_png = PNG_1X1.to_vec();
    grp_png.extend_from_slice(b"grp");
    let mut fb_png = PNG_1X1.to_vec();
    fb_png.extend_from_slice(b"fb");
    let grp_media = "xl/media/grp_pic.png".to_string();
    let fb_media = "xl/media/fb_pic.png".to_string();

    let old_draw = read_part_str(&path, &draw_part);
    let grp_anchor = concat!(
        r#"<xdr:twoCellAnchor>"#,
        r#"<xdr:from><xdr:col>4</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>1</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>"#,
        r#"<xdr:to><xdr:col>7</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>4</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>"#,
        r#"<xdr:grpSp>"#,
        r#"<xdr:nvGrpSpPr><xdr:cNvPr id="50" name="组合 1"/><xdr:cNvGrpSpPr/></xdr:nvGrpSpPr>"#,
        r#"<xdr:grpSpPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="100" cy="100"/><a:chOff x="0" y="0"/><a:chExt cx="100" cy="100"/></a:xfrm></xdr:grpSpPr>"#,
        r#"<xdr:pic><xdr:nvPicPr><xdr:cNvPr id="51" name="组内图"/><xdr:cNvPicPr/></xdr:nvPicPr>"#,
        r#"<xdr:blipFill><a:blip r:embed="rIdGrp1"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill>"#,
        r#"<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="50" cy="50"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr>"#,
        r#"</xdr:pic></xdr:grpSp><xdr:clientData/></xdr:twoCellAnchor>"#,
        r#"<mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006" xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex">"#,
        r#"<mc:Choice Requires="cx"><xdr:twoCellAnchor><xdr:from><xdr:col>8</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>10</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>3</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:graphicFrame><xdr:nvGraphicFramePr><xdr:cNvPr id="60" name="CX"/><xdr:cNvGraphicFramePr/></xdr:nvGraphicFramePr><xdr:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></xdr:xfrm><a:graphic><a:graphicData uri="http://schemas.microsoft.com/office/drawing/2014/chartex"><cx:chart r:id="rIdCx1"/></a:graphicData></a:graphic></xdr:graphicFrame><xdr:clientData/></xdr:twoCellAnchor></mc:Choice>"#,
        r#"<mc:Fallback><xdr:twoCellAnchor><xdr:from><xdr:col>8</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from><xdr:to><xdr:col>10</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>3</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to><xdr:pic><xdr:nvPicPr><xdr:cNvPr id="61" name="CXFallback"/><xdr:cNvPicPr/></xdr:nvPicPr><xdr:blipFill><a:blip r:embed="rIdFb1"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill><xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="50" cy="50"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr></xdr:pic><xdr:clientData/></xdr:twoCellAnchor></mc:Fallback>"#,
        r#"</mc:AlternateContent>"#,
    );
    let patched_draw = old_draw.replace("</xdr:wsDr>", &format!("{grp_anchor}</xdr:wsDr>"));
    let old_rels = read_part_str(&path, &draw_rels);
    let patched_rels = old_rels.replace(
        "</Relationships>",
        concat!(
            r#"<Relationship Id="rIdGrp1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/grp_pic.png"/>"#,
            r#"<Relationship Id="rIdFb1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/fb_pic.png"/>"#,
            r#"<Relationship Id="rIdCx1" Type="http://schemas.microsoft.com/office/2014/relationships/chartEx" Target="../charts/chartEx1.xml"/>"#,
            "</Relationships>",
        ),
    );
    let chart_ex_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><cx:chartSpace xmlns:cx="http://schemas.microsoft.com/office/drawing/2014/chartex"><cx:chart><cx:plotArea><cx:plotAreaRegion><cx:series layoutId="waterfall"/></cx:plotAreaRegion></cx:plotArea></cx:chart></cx:chartSpace>"#;
    sheetcore::fixups::write_parts(
        &path,
        &[
            (grp_media, grp_png),
            (fb_media, fb_png),
            ("xl/charts/chartEx1.xml".into(), chart_ex_xml.as_bytes().to_vec()),
            (draw_part.clone(), patched_draw.into_bytes()),
            (draw_rels.clone(), patched_rels.into_bytes()),
        ],
    )
    .unwrap();

    // Load: ONLY the standalone picture belongs to `sheet.pictures`, and the grpSp is in `foreign_anchors`.
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(
        loaded.sheets[0].pictures.len(),
        1,
        "grouped pic & AlternateContent fallback must not be parsed as standalone pictures"
    );
    assert_eq!(loaded.sheets[0].pictures[0].name, "独立图");
    assert_eq!(
        loaded.sheets[0].foreign_anchors.len(),
        1,
        "picture-bearing grpSp must be tracked as a shiftable ForeignAnchor"
    );
    assert_eq!(loaded.sheets[0].foreign_anchors[0].from.2, 1);

    // Insert 2 rows at row 0, dirty pictures by adding a second standalone picture, and save.
    sheetcore::structural::apply_structural_wb(
        &mut loaded,
        0,
        &sheetcore::structural::Structural::InsertRows { at: 0, n: 2 },
    );
    loaded.sheets[0].pictures.push(Picture {
        rect: (6, 0, 8, 2),
        part: sheetcore::pic_write::memory_part(b"not-used", "png"),
        data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "新增图".into(),
        ..Default::default()
    });
    loaded.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &loaded).unwrap();

    let saved_draw = read_part_str(&path, &draw_part);
    let saved_rels = read_part_str(&path, &draw_rels);
    roxmltree::Document::parse(&saved_draw).expect("saved drawing XML must be well-formed");
    roxmltree::Document::parse(&saved_rels).expect("saved rels XML must be well-formed");
    assert!(saved_draw.contains("<xdr:grpSp>"), "grpSp must survive save");
    assert!(saved_draw.contains("r:embed=\"rIdGrp1\""), "grpSp inner pic must survive save");
    assert!(saved_draw.contains("r:embed=\"rIdFb1\""), "AlternateContent fallback pic must survive save");
    assert!(saved_rels.contains("Id=\"rIdGrp1\""), "grpSp image rel must be preserved");
    assert!(saved_rels.contains("Id=\"rIdFb1\""), "AlternateContent fallback rel must be preserved");

    // Reload and confirm grpSp anchor shifted from row 1..4 -> row 3..6 and standalone pictures == 2.
    let reloaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reloaded.sheets[0].pictures.len(), 2);
    assert_eq!(reloaded.sheets[0].foreign_anchors.len(), 1);
    assert_eq!(reloaded.sheets[0].foreign_anchors[0].from.2, 3);
    assert_eq!(reloaded.sheets[0].foreign_anchors[0].to.unwrap().2, 6);
}

#[test]
fn h13_cjk_kumimoji_multiline_color_blipfill_textlink_macro_roundtrip() {
    // 1. CJK `kumimoji="1"` must NOT parse as italic; `id` must come from `cNvPr`, not `r:id`/`guid`.
    let xml = format!(
        r#"<?xml version="1.0"?><xdr:wsDr {DRAW_NS}>
<xdr:twoCellAnchor editAs="oneCell">
<xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
<xdr:to><xdr:col>3</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>3</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
<xdr:sp macro="Sheet1.RunReport" textlink="Sheet1!$A$1" guid="999">
<xdr:nvSpPr><xdr:cNvPr id="42" name="中文说明"/><xdr:cNvSpPr txBox="1"/></xdr:nvSpPr>
<xdr:spPr>
  <a:xfrm><a:off x="0" y="0"/><a:ext cx="100" cy="100"/></a:xfrm>
  <a:prstGeom prst="rect"><a:avLst/></a:prstGeom>
  <a:blipFill><a:blip r:embed="rId9"/><a:stretch><a:fillRect/></a:stretch></a:blipFill>
  <a:effectDag/>
</xdr:spPr>
<xdr:style><a:lnRef idx="1"><a:schemeClr val="accent1"/></a:lnRef><a:fillRef idx="3"><a:schemeClr val="accent1"/></a:fillRef><a:effectRef idx="2"><a:schemeClr val="accent1"/></a:effectRef><a:fontRef idx="minor"><a:schemeClr val="lt1"/></a:fontRef></xdr:style>
<xdr:txBody>
  <a:bodyPr wrap="square" anchor="t"/>
  <a:lstStyle/>
  <a:p><a:r><a:rPr kumimoji="1" lang="zh-CN" sz="1200"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:rPr><a:t>第一行</a:t></a:r><a:br/><a:r><a:rPr kumimoji="1" lang="zh-CN" sz="1200"/><a:t>折行</a:t></a:r></a:p>
  <a:p/>
  <a:p><a:r><a:rPr kumimoji="1" lang="zh-CN" sz="1200"/><a:t>第三段</a:t></a:r></a:p>
</xdr:txBody>
</xdr:sp><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#
    );

    let parsed = sheetcore::textbox::parse_drawing(&xml);
    assert_eq!(parsed.len(), 1);
    let mut tb = parsed[0].clone();
    assert_eq!(tb.id, 42, "id must come from cNvPr, not guid");
    assert_eq!(tb.name, "中文说明");
    assert!(!tb.italic, "kumimoji=\"1\" must not set italic=true");
    assert_eq!(tb.text, "第一行\n折行\n\n第三段", "blank lines and <a:br/> must be preserved");
    assert_eq!(tb.textlink, "Sheet1!$A$1");
    assert_eq!(tb.macro_name, "Sheet1.RunReport");

    // 2. Delta edit: change fill (must strip blipFill and insert before effectDag), text (multi-line with blank line),
    //    and color (must replace schemeClr / expand self-closing rPr), preserving <xdr:style>, textlink, macro.
    tb.fill = Some([0x12, 0x34, 0x56]);
    tb.color = [0xCC, 0x11, 0x22];
    tb.text = "甲\n\n丙".into();
    tb.bold = true;
    assert!(tb.rewrite_textlink(|s| s.replace("Sheet1!", "报表!")));
    assert_eq!(tb.textlink, "报表!$A$1");

    let rewritten = sheetcore::textbox::rewrite_drawing(&xml, std::slice::from_ref(&tb));
    roxmltree::Document::parse(&rewritten).expect("rewritten XML must be well-formed");
    assert!(!rewritten.contains("blipFill"), "blipFill must be stripped when fill is replaced");
    let fill_pos = rewritten.find("<a:solidFill><a:srgbClr val=\"123456\"").unwrap();
    let dag_pos = rewritten.find("<a:effectDag").unwrap();
    assert!(fill_pos < dag_pos, "solidFill must precede effectDag in CT_ShapeProperties");
    assert!(rewritten.contains("<xdr:style>"), "delta edit must preserve <xdr:style>");
    assert!(rewritten.contains("macro=\"Sheet1.RunReport\""));
    assert!(rewritten.contains("textlink=\"报表!$A$1\""));
    assert_eq!(rewritten.matches("<a:p>").count(), 3, "multi-line edit must split into 3 <a:p> paragraphs");

    let back = sheetcore::textbox::parse_drawing(&rewritten);
    assert_eq!(back[0].text, "甲\n\n丙");
    assert_eq!(back[0].color, [0xCC, 0x11, 0x22]);
    assert_eq!(back[0].fill, Some([0x12, 0x34, 0x56]));
    assert!(back[0].bold);
    assert!(!back[0].italic);
    assert_eq!(back[0].textlink, "报表!$A$1");
    assert_eq!(back[0].macro_name, "Sheet1.RunReport");

    // 3. Color-only delta edit on self-closing <a:rPr .../> and originally empty <a:p/> shape.
    let self_closing_xml = format!(
        r#"<?xml version="1.0"?><xdr:wsDr {DRAW_NS}>
<xdr:twoCellAnchor><xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
<xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
<xdr:sp macro="" textlink=""><xdr:nvSpPr><xdr:cNvPr id="5" name="自闭合"/><xdr:cNvSpPr txBox="1"/></xdr:nvSpPr>
<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr>
<xdr:txBody><a:bodyPr wrap="square"/><a:lstStyle/><a:p><a:r><a:rPr lang="zh-CN" sz="1100"/><a:t>原文本</a:t></a:r></a:p></xdr:txBody>
</xdr:sp><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#
    );
    let mut sc = sheetcore::textbox::parse_drawing(&self_closing_xml).remove(0);
    sc.color = [0x00, 0xAA, 0x44];
    let sc_out = sheetcore::textbox::rewrite_drawing(&self_closing_xml, std::slice::from_ref(&sc));
    roxmltree::Document::parse(&sc_out).expect("self-closing rPr rewrite must be valid XML");
    assert_eq!(sheetcore::textbox::parse_drawing(&sc_out)[0].color, [0x00, 0xAA, 0x44]);

    let empty_shape_xml = self_closing_xml
        .replace(
            r#"<a:p><a:r><a:rPr lang="zh-CN" sz="1100"/><a:t>原文本</a:t></a:r></a:p>"#,
            r#"<a:p/>"#,
        );
    let mut emp = sheetcore::textbox::parse_drawing(&empty_shape_xml).remove(0);
    assert_eq!(emp.text, "");
    emp.text = "新行1\n新行2".into();
    emp.size = 16.0;
    emp.bold = true;
    emp.color = [0x22, 0x44, 0x88];
    let emp_out = sheetcore::textbox::rewrite_drawing(&empty_shape_xml, std::slice::from_ref(&emp));
    roxmltree::Document::parse(&emp_out).expect("empty shape edit must be valid XML");
    let emp_back = sheetcore::textbox::parse_drawing(&emp_out).remove(0);
    assert_eq!(emp_back.text, "新行1\n新行2");
    assert!((emp_back.size - 16.0).abs() < 0.05);
    assert!(emp_back.bold);
    assert_eq!(emp_back.color, [0x22, 0x44, 0x88]);

    // 4. Single-quoted attribute rewritten with apostrophe (e.g. Excel quoted sheet `'Sheet 2'!$A$1`) must stay well-formed XML.
    let sq_xml = self_closing_xml.replace(
        r#"<xdr:sp macro="" textlink="">"#,
        r#"<xdr:sp macro='' textlink='Sheet1!$A$1'>"#,
    );
    let mut sq = sheetcore::textbox::parse_drawing(&sq_xml).remove(0);
    assert_eq!(sq.textlink, "Sheet1!$A$1");
    assert!(sq.rewrite_textlink(|_| "'Sheet 2'!$A$1".into()));
    let sq_out = sheetcore::textbox::rewrite_drawing(&sq_xml, std::slice::from_ref(&sq));
    roxmltree::Document::parse(&sq_out)
        .expect("single-quoted textlink with apostrophes must produce valid XML");
    assert_eq!(
        sheetcore::textbox::parse_drawing(&sq_out)[0].textlink,
        "'Sheet 2'!$A$1"
    );
}

const PNG_1X1_RED: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x01, 0x73, 0x52, 0x47, 0x42, 0x00, 0xAE, 0xCE, 0x1C, 0xE9, 0x00, 0x00,
    0x00, 0x04, 0x67, 0x41, 0x4D, 0x41, 0x00, 0x00, 0xB1, 0x8F, 0x0B, 0xFC, 0x61, 0x05, 0x00, 0x00,
    0x00, 0x09, 0x70, 0x48, 0x59, 0x73, 0x00, 0x00, 0x0E, 0xC3, 0x00, 0x00, 0x0E, 0xC3, 0x01, 0xC7,
    0x6F, 0xA8, 0x64, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x18, 0x57, 0x63, 0xF8, 0xCF,
    0xC0, 0xF0, 0x1F, 0x00, 0x05, 0x00, 0x01, 0xFF, 0xA6, 0x5C, 0x9B, 0x5D, 0x00, 0x00, 0x00, 0x00,
    0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

const PNG_1X1_GREEN: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x01, 0x73, 0x52, 0x47, 0x42, 0x00, 0xAE, 0xCE, 0x1C, 0xE9, 0x00, 0x00,
    0x00, 0x04, 0x67, 0x41, 0x4D, 0x41, 0x00, 0x00, 0xB1, 0x8F, 0x0B, 0xFC, 0x61, 0x05, 0x00, 0x00,
    0x00, 0x09, 0x70, 0x48, 0x59, 0x73, 0x00, 0x00, 0x0E, 0xC3, 0x00, 0x00, 0x0E, 0xC3, 0x01, 0xC7,
    0x6F, 0xA8, 0x64, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x18, 0x57, 0x63, 0x60, 0xF8,
    0xCF, 0xF0, 0x1F, 0x00, 0x04, 0x01, 0x01, 0xFF, 0x5E, 0x2E, 0xE1, 0xA5, 0x00, 0x00, 0x00, 0x00,
    0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

const PNG_1X1_BLUE: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x01, 0x73, 0x52, 0x47, 0x42, 0x00, 0xAE, 0xCE, 0x1C, 0xE9, 0x00, 0x00,
    0x00, 0x04, 0x67, 0x41, 0x4D, 0x41, 0x00, 0x00, 0xB1, 0x8F, 0x0B, 0xFC, 0x61, 0x05, 0x00, 0x00,
    0x00, 0x09, 0x70, 0x48, 0x59, 0x73, 0x00, 0x00, 0x0E, 0xC3, 0x00, 0x00, 0x0E, 0xC3, 0x01, 0xC7,
    0x6F, 0xA8, 0x64, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x18, 0x57, 0x63, 0x60, 0x60,
    0xF8, 0xFF, 0x1F, 0x00, 0x03, 0x02, 0x01, 0xFF, 0xC9, 0xB2, 0xAD, 0xEE, 0x00, 0x00, 0x00, 0x00,
    0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// Build an Excel 365 Place-in-Cell image workbook with complete `xl/richData/` + `richValueRel` + `_rels` + 3 distinct PNGs + `vm="1/2/3"`.
pub(crate) fn write_place_in_cell_xlsx(path: &Path) {
    let mut wb = Workbook::new_blank();
    wb.sheets[0].set(0, 0, Cell { value: Value::Error(sheetcore::formula::ErrKind::Value), formula: None });
    wb.sheets[0].set(0, 1, Cell { value: Value::Number(20.0), formula: None });
    wb.sheets[0].set(1, 0, Cell { value: Value::Error(sheetcore::formula::ErrKind::Value), formula: None });
    wb.sheets[0].set(1, 1, Cell { value: Value::Number(10.0), formula: None });
    wb.sheets[0].set(2, 0, Cell { value: Value::Error(sheetcore::formula::ErrKind::Value), formula: None });
    wb.sheets[0].set(2, 1, Cell { value: Value::Number(30.0), formula: None });
    sheetcore::xlsx::save_atomic(path, &wb).unwrap();

    let sheet_xml = read_part_str(path, "xl/worksheets/sheet1.xml")
        .replace(r#"<c r="A1""#, r#"<c r="A1" vm="1""#)
        .replace(r#"<c r="A2""#, r#"<c r="A2" vm="2""#)
        .replace(r#"<c r="A3""#, r#"<c r="A3" vm="3""#);
    assert!(sheet_xml.contains(r#"vm="1""#) && sheet_xml.contains(r#"vm="3""#));

    let metadata_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:xlrd="http://schemas.microsoft.com/office/spreadsheetml/2017/richdata">"#,
        r#"<metadataTypes count="1"><metadataType name="XLRICHVALUE" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1"/></metadataTypes>"#,
        r#"<futureMetadata name="XLRICHVALUE" count="3">"#,
        r#"<bk><extLst><ext uri="{3e2802c4-a4d2-4d8b-9148-e3be6c30e623}"><xlrd:rvb i="0"/></ext></extLst></bk>"#,
        r#"<bk><extLst><ext uri="{3e2802c4-a4d2-4d8b-9148-e3be6c30e623}"><xlrd:rvb i="1"/></ext></extLst></bk>"#,
        r#"<bk><extLst><ext uri="{3e2802c4-a4d2-4d8b-9148-e3be6c30e623}"><xlrd:rvb i="2"/></ext></extLst></bk>"#,
        r#"</futureMetadata>"#,
        r#"<valueMetadata count="3"><bk><rc t="1" v="0"/></bk><bk><rc t="1" v="1"/></bk><bk><rc t="1" v="2"/></bk></valueMetadata>"#,
        r#"</metadata>"#,
    );
    let rv_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<rvData xmlns="http://schemas.microsoft.com/office/spreadsheetml/2017/richdata" count="3">"#,
        r#"<rv s="0"><v>0</v><v>5</v></rv>"#,
        r#"<rv s="0"><v>1</v><v>5</v></rv>"#,
        r#"<rv s="0"><v>2</v><v>5</v></rv>"#,
        r#"</rvData>"#,
    );
    let rvs_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<rvStructures xmlns="http://schemas.microsoft.com/office/spreadsheetml/2017/richdata" count="1">"#,
        r#"<s t="_localImage"><k n="_rvRel:LocalImageIdentifier" t="i"/><k n="CalcOrigin" t="i"/></s>"#,
        r#"</rvStructures>"#,
    );
    let rvt_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?><rvTypesInfo xmlns="http://schemas.microsoft.com/office/spreadsheetml/2017/richdata2"/>"#;
    let rv_rel_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<richValueRels xmlns="http://schemas.microsoft.com/office/spreadsheetml/2022/richvaluerel" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
        r#"<rel r:id="rId1"/><rel r:id="rId2"/><rel r:id="rId3"/>"#,
        r#"</richValueRels>"#,
    );
    let rv_rel_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image1.png"/>"#,
        r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image2.png"/>"#,
        r#"<Relationship Id="rId3" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/image3.png"/>"#,
        r#"</Relationships>"#,
    );
    let wb_rels = read_part_str(path, "xl/_rels/workbook.xml.rels").replace(
        "</Relationships>",
        concat!(
            r#"<Relationship Id="rIdMeta90" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sheetMetadata" Target="metadata.xml"/>"#,
            r#"<Relationship Id="rIdRv91" Type="http://schemas.microsoft.com/office/2017/06/relationships/rdRichValue" Target="richData/rdrichvalue.xml"/>"#,
            r#"<Relationship Id="rIdRvs92" Type="http://schemas.microsoft.com/office/2017/06/relationships/rdRichValueStructure" Target="richData/rdrichvaluestructure.xml"/>"#,
            r#"<Relationship Id="rIdRvt93" Type="http://schemas.microsoft.com/office/2017/06/relationships/rdRichValueTypes" Target="richData/rdRichValueTypes.xml"/>"#,
            r#"<Relationship Id="rIdRvRel94" Type="http://schemas.microsoft.com/office/2022/10/relationships/richValueRel" Target="richData/richValueRel.xml"/>"#,
            "</Relationships>",
        ),
    );
    let orig_ct = read_part_str(path, "[Content_Types].xml");
    let png_default = if orig_ct.contains(r#"Extension="png""#) {
        ""
    } else {
        r#"<Default Extension="png" ContentType="image/png"/>"#
    };
    let ct = orig_ct.replace(
        "</Types>",
        &format!(
            "{png_default}{}",
            concat!(
                r#"<Override PartName="/xl/metadata.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml"/>"#,
                r#"<Override PartName="/xl/richData/rdrichvalue.xml" ContentType="application/vnd.ms-excel.rdrichvalue+xml"/>"#,
                r#"<Override PartName="/xl/richData/rdrichvaluestructure.xml" ContentType="application/vnd.ms-excel.rdrichvaluestructure+xml"/>"#,
                r#"<Override PartName="/xl/richData/rdRichValueTypes.xml" ContentType="application/vnd.ms-excel.rdrichvaluetypes+xml"/>"#,
                r#"<Override PartName="/xl/richData/richValueRel.xml" ContentType="application/vnd.ms-excel.richvaluerel+xml"/>"#,
                "</Types>",
            )
        ),
    );
    sheetcore::fixups::write_parts(
        path,
        &[
            ("xl/worksheets/sheet1.xml".into(), sheet_xml.into_bytes()),
            ("xl/metadata.xml".into(), metadata_xml.as_bytes().to_vec()),
            ("xl/richData/rdrichvalue.xml".into(), rv_xml.as_bytes().to_vec()),
            ("xl/richData/rdrichvaluestructure.xml".into(), rvs_xml.as_bytes().to_vec()),
            ("xl/richData/rdRichValueTypes.xml".into(), rvt_xml.as_bytes().to_vec()),
            ("xl/richData/richValueRel.xml".into(), rv_rel_xml.as_bytes().to_vec()),
            ("xl/richData/_rels/richValueRel.xml.rels".into(), rv_rel_rels.as_bytes().to_vec()),
            ("xl/media/image1.png".into(), PNG_1X1_RED.to_vec()),
            ("xl/media/image2.png".into(), PNG_1X1_GREEN.to_vec()),
            ("xl/media/image3.png".into(), PNG_1X1_BLUE.to_vec()),
            ("xl/_rels/workbook.xml.rels".into(), wb_rels.into_bytes()),
            ("[Content_Types].xml".into(), ct.into_bytes()),
        ],
    )
    .unwrap();
}

/// Resolve a cell's `vm` attribute end-to-end through:
/// `sheet1.xml` (`vm`) -> `xl/_rels/workbook.xml.rels` -> `metadata.xml` (`valueMetadata` -> `futureMetadata[XLRICHVALUE]`)
/// -> `rdrichvalue.xml` + `rdrichvaluestructure.xml` (`_localImage`/`_rvRel:LocalImageIdentifier`)
/// -> `richValueRel.xml` -> `_rels/richValueRel.xml.rels` -> `xl/media/*.png` bytes.
fn resolve_cell_vm_media_bytes(path: &Path, cell_ref: &str) -> Option<Vec<u8>> {
    fn resolve_opc_rel(rels_xml: &str, rel_type_suffix: &str, base_dir: &str) -> Option<String> {
        let doc = roxmltree::Document::parse(rels_xml).ok()?;
        let rel = doc
            .descendants()
            .find(|n| {
                n.is_element()
                    && n.tag_name().name() == "Relationship"
                    && n.attribute("Type")
                        .is_some_and(|t| t.ends_with(rel_type_suffix))
            })?;
        let target = rel.attribute("Target")?;
        Some(join_opc_path(base_dir, target))
    }
    fn join_opc_path(base_dir: &str, target: &str) -> String {
        let mut segs: Vec<&str> = if target.starts_with('/') {
            Vec::new()
        } else {
            base_dir.split('/').filter(|s| !s.is_empty()).collect()
        };
        for seg in target.trim_start_matches('/').split('/') {
            match seg {
                "" | "." => {}
                ".." => {
                    segs.pop();
                }
                other => segs.push(other),
            }
        }
        segs.join("/")
    }

    let vm = *sheet_vm_map(path).get(cell_ref)?;
    let vm_idx = vm.checked_sub(1)? as usize;

    let wb_rels = read_part_str(path, "xl/_rels/workbook.xml.rels");
    let meta_part = resolve_opc_rel(&wb_rels, "/sheetMetadata", "xl")?;
    let rv_part = resolve_opc_rel(&wb_rels, "/rdRichValue", "xl")?;
    let rvs_part = resolve_opc_rel(&wb_rels, "/rdRichValueStructure", "xl")?;
    let rv_rel_part = resolve_opc_rel(&wb_rels, "/richValueRel", "xl")?;

    let meta_xml = read_part_str(path, &meta_part);
    let meta_doc = roxmltree::Document::parse(&meta_xml).ok()?;
    let types_node = meta_doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "metadataTypes")?;
    let xlrich_t = types_node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "metadataType")
        .position(|n| n.attribute("name") == Some("XLRICHVALUE"))?
        + 1;
    let val_meta = meta_doc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "valueMetadata")?;
    let bk = val_meta
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "bk")
        .nth(vm_idx)?;
    let rc = bk
        .children()
        .find(|n| {
            n.is_element()
                && n.tag_name().name() == "rc"
                && n.attribute("t").and_then(|t| t.parse::<usize>().ok()) == Some(xlrich_t)
        })?;
    let future_idx = rc.attribute("v")?.parse::<usize>().ok()?;
    let future_meta = meta_doc.descendants().find(|n| {
        n.is_element()
            && n.tag_name().name() == "futureMetadata"
            && n.attribute("name") == Some("XLRICHVALUE")
    })?;
    let future_bk = future_meta
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "bk")
        .nth(future_idx)?;
    let rv_idx = future_bk
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "rvb")?
        .attribute("i")?
        .parse::<usize>()
        .ok()?;

    let rvs_xml = read_part_str(path, &rvs_part);
    let rvs_doc = roxmltree::Document::parse(&rvs_xml).ok()?;
    let schemas: Vec<_> = rvs_doc
        .root_element()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "s")
        .collect();

    let rv_xml = read_part_str(path, &rv_part);
    let rv_doc = roxmltree::Document::parse(&rv_xml).ok()?;
    let rv_node = rv_doc
        .root_element()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "rv")
        .nth(rv_idx)?;
    let schema_idx = rv_node.attribute("s")?.parse::<usize>().ok()?;
    let schema = schemas.get(schema_idx)?;
    if schema.attribute("t") != Some("_localImage") {
        return None;
    }
    let img_key_slot = schema
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "k")
        .position(|n| n.attribute("n") == Some("_rvRel:LocalImageIdentifier"))?;
    let rel_idx = rv_node
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "v")
        .nth(img_key_slot)?
        .text()?
        .trim()
        .parse::<usize>()
        .ok()?;

    let rv_rel_xml = read_part_str(path, &rv_rel_part);
    let rv_rel_doc = roxmltree::Document::parse(&rv_rel_xml).ok()?;
    let rel_node = rv_rel_doc
        .root_element()
        .children()
        .filter(|n| n.is_element() && n.tag_name().name() == "rel")
        .nth(rel_idx)?;
    let rid = rel_node
        .attributes()
        .find(|a| a.name() == "id")?
        .value();

    let (rv_rel_dir, rv_rel_file) = rv_rel_part.rsplit_once('/')?;
    let rv_rel_rels_part = format!("{rv_rel_dir}/_rels/{rv_rel_file}.rels");
    let rv_rel_rels_xml = read_part_str(path, &rv_rel_rels_part);
    let rv_rel_rels_doc = roxmltree::Document::parse(&rv_rel_rels_xml).ok()?;
    let media_rel = rv_rel_rels_doc.descendants().find(|n| {
        n.is_element()
            && n.tag_name().name() == "Relationship"
            && n.attribute("Id") == Some(rid)
            && n.attribute("Type").is_some_and(|t| t.ends_with("/image"))
    })?;
    let media_part = join_opc_path(rv_rel_dir, media_rel.attribute("Target")?);
    sheetcore::fixups::read_part_file(path, &media_part)
}

pub(crate) fn sheet_vm_map(path: &Path) -> std::collections::BTreeMap<String, u32> {
    let xml = read_part_str(path, "xl/worksheets/sheet1.xml");
    let doc = roxmltree::Document::parse(&xml).unwrap();
    doc.descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "c")
        .filter_map(|n| {
            let r = n.attribute("r")?.to_string();
            let vm = n.attribute("vm")?.parse::<u32>().ok()?;
            Some((r, vm))
        })
        .collect()
}

#[test]
fn h14_excel365_place_in_cell_vm_follows_insert_delete_col_sort_shift_and_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("place_in_cell.xlsx");
    write_place_in_cell_xlsx(&src);

    // 1. Load captures all vm entries, and each vm resolves end-to-end to its distinct PNG bytes.
    assert_eq!(resolve_cell_vm_media_bytes(&src, "A1").as_deref(), Some(PNG_1X1_RED));
    assert_eq!(resolve_cell_vm_media_bytes(&src, "A2").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(resolve_cell_vm_media_bytes(&src, "A3").as_deref(), Some(PNG_1X1_BLUE));
    let mut wb = sheetcore::xlsx::load(&src).unwrap();
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(0, 0)), Some(&1));
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(1, 0)), Some(&2));
    assert_eq!(wb.sheets[0].rich_vm.get(&CellRef::new(2, 0)), Some(&3));

    // 2. Insert 2 rows at row 0 -> A1:A3 shifts to A3:A5.
    sheetcore::structural::apply_structural_wb(
        &mut wb,
        0,
        &sheetcore::structural::Structural::InsertRows { at: 0, n: 2 },
    );
    let after_ins_row = dir.path().join("after_ins_row.xlsx");
    sheetcore::xlsx::save_atomic(&after_ins_row, &wb).unwrap();
    let vms = sheet_vm_map(&after_ins_row);
    assert_eq!(vms.get("A1"), None);
    assert_eq!(vms.get("A3"), Some(&1));
    assert_eq!(vms.get("A4"), Some(&2));
    assert_eq!(vms.get("A5"), Some(&3));
    assert_eq!(resolve_cell_vm_media_bytes(&after_ins_row, "A3").as_deref(), Some(PNG_1X1_RED));
    assert_eq!(resolve_cell_vm_media_bytes(&after_ins_row, "A4").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(resolve_cell_vm_media_bytes(&after_ins_row, "A5").as_deref(), Some(PNG_1X1_BLUE));

    // 3. Delete row 2 (A3 which had vm=1) -> A4(vm=2), A5(vm=3) move up to A3, A4.
    let mut wb = sheetcore::xlsx::load(&after_ins_row).unwrap();
    sheetcore::structural::apply_structural_wb(
        &mut wb,
        0,
        &sheetcore::structural::Structural::DeleteRows { at: 2, n: 1 },
    );
    let after_del_row = dir.path().join("after_del_row.xlsx");
    sheetcore::xlsx::save_atomic(&after_del_row, &wb).unwrap();
    let vms = sheet_vm_map(&after_del_row);
    assert_eq!(vms.len(), 2, "{vms:?}");
    assert_eq!(vms.get("A3"), Some(&2));
    assert_eq!(vms.get("A4"), Some(&3));
    assert_eq!(resolve_cell_vm_media_bytes(&after_del_row, "A3").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(resolve_cell_vm_media_bytes(&after_del_row, "A4").as_deref(), Some(PNG_1X1_BLUE));

    // 4. Insert 1 column at col 0 -> A3:A4 moves to B3:B4 (numeric sort keys move to C3:C4: 10, 30).
    let mut wb = sheetcore::xlsx::load(&after_del_row).unwrap();
    sheetcore::structural::apply_structural_wb(
        &mut wb,
        0,
        &sheetcore::structural::Structural::InsertCols { at: 0, n: 1 },
    );
    let after_ins_col = dir.path().join("after_ins_col.xlsx");
    sheetcore::xlsx::save_atomic(&after_ins_col, &wb).unwrap();
    let vms = sheet_vm_map(&after_ins_col);
    assert_eq!(vms.get("A3"), None);
    assert_eq!(vms.get("B3"), Some(&2));
    assert_eq!(vms.get("B4"), Some(&3));
    assert_eq!(resolve_cell_vm_media_bytes(&after_ins_col, "B3").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(resolve_cell_vm_media_bytes(&after_ins_col, "B4").as_deref(), Some(PNG_1X1_BLUE));

    // 5. Sort B3:C4 descending by col C (10 vs 30) -> B3 gets vm=3, B4 gets vm=2!
    //    Also add a #CALC! modern error at E1 to confirm coexistence with XLRICHVALUE.
    let mut wb = sheetcore::xlsx::load(&after_ins_col).unwrap();
    sheetcore::sort_filter::sort_range(&mut wb.sheets[0], 2, 1, 3, 2, 2, false).unwrap();
    wb.sheets[0].set(
        0,
        4,
        Cell {
            value: Value::Error(sheetcore::formula::ErrKind::Calc),
            formula: None,
        },
    );
    let after_sort = dir.path().join("after_sort.xlsx");
    sheetcore::xlsx::save_atomic(&after_sort, &wb).unwrap();
    let vms = sheet_vm_map(&after_sort);
    assert_eq!(vms.get("B3"), Some(&3), "sorted row must carry vm=3: {vms:?}");
    assert_eq!(vms.get("B4"), Some(&2), "sorted row must carry vm=2: {vms:?}");
    assert!(vms.get("E1").is_some_and(|&v| v > 3), "new #CALC! must get fresh vm > 3: {vms:?}");
    assert_eq!(resolve_cell_vm_media_bytes(&after_sort, "B3").as_deref(), Some(PNG_1X1_BLUE));
    assert_eq!(resolve_cell_vm_media_bytes(&after_sort, "B4").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(
        resolve_cell_vm_media_bytes(&after_sort, "E1"),
        None,
        "#CALC! error vm must not resolve as a _localImage PNG"
    );
    let reloaded_sort = sheetcore::xlsx::load(&after_sort).unwrap();
    assert_eq!(
        reloaded_sort.sheets[0].value(0, 4),
        Value::Error(sheetcore::formula::ErrKind::Calc)
    );

    // 6. Horizontal cell shift right on B3:B3 -> B3(vm=3) moves to C3(vm=3),
    //    and overwriting B4 with plain text clears vm=2!
    let mut wb = reloaded_sort;
    sheetcore::cells::insert(&mut wb.sheets[0], (2, 1, 2, 1), sheetcore::cells::Shift::Horizontal, 1);
    wb.sheets[0].set(3, 1, Cell { value: Value::text("已替换"), formula: None });
    let after_shift_and_clear = dir.path().join("after_shift_and_clear.xlsx");
    sheetcore::xlsx::save_atomic(&after_shift_and_clear, &wb).unwrap();
    let vms = sheet_vm_map(&after_shift_and_clear);
    assert_eq!(vms.get("B3"), None, "shifted-out cell must have no vm: {vms:?}");
    assert_eq!(vms.get("C3"), Some(&3), "horizontally shifted cell must keep vm=3: {vms:?}");
    assert_eq!(vms.get("B4"), None, "overwritten cell must drop stale vm=2: {vms:?}");
    assert_eq!(resolve_cell_vm_media_bytes(&after_shift_and_clear, "B3"), None);
    assert_eq!(resolve_cell_vm_media_bytes(&after_shift_and_clear, "C3").as_deref(), Some(PNG_1X1_BLUE));
    assert_eq!(resolve_cell_vm_media_bytes(&after_shift_and_clear, "B4"), None);
}

#[test]
fn m5p3d2_1307_place_in_cell_vm_chain_resolves_to_exact_png_bytes_across_moves() {
    assert_ne!(PNG_1X1_RED, PNG_1X1_GREEN);
    assert_ne!(PNG_1X1_GREEN, PNG_1X1_BLUE);
    assert_ne!(PNG_1X1_RED, PNG_1X1_BLUE);

    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("complete_vm_media.xlsx");
    write_place_in_cell_xlsx(&src);

    // 1. Plain save/reopen preserves the entire vm -> metadata -> rdrichvalue -> richValueRel -> _rels -> xl/media/*.png chain.
    let mut wb = sheetcore::xlsx::load(&src).unwrap();
    let plain_rt = dir.path().join("plain_rt.xlsx");
    sheetcore::xlsx::save_atomic(&plain_rt, &wb).unwrap();
    assert_eq!(resolve_cell_vm_media_bytes(&plain_rt, "A1").as_deref(), Some(PNG_1X1_RED));
    assert_eq!(resolve_cell_vm_media_bytes(&plain_rt, "A2").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(resolve_cell_vm_media_bytes(&plain_rt, "A3").as_deref(), Some(PNG_1X1_BLUE));

    // 2. Sort ascending by col B (20, 10, 30 -> 10, 20, 30) swaps A1(RED) and A2(GREEN) while keeping A3(BLUE).
    sheetcore::sort_filter::sort_range(&mut wb.sheets[0], 0, 0, 2, 1, 1, true).unwrap();
    let sorted_path = dir.path().join("sorted_media.xlsx");
    sheetcore::xlsx::save_atomic(&sorted_path, &wb).unwrap();
    assert_eq!(resolve_cell_vm_media_bytes(&sorted_path, "A1").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(resolve_cell_vm_media_bytes(&sorted_path, "A2").as_deref(), Some(PNG_1X1_RED));
    assert_eq!(resolve_cell_vm_media_bytes(&sorted_path, "A3").as_deref(), Some(PNG_1X1_BLUE));

    // 3. Reopen and insert 3 rows at row 1 -> A1(GREEN) stays at A1, A2:A3(RED, BLUE) move to A5:A6.
    let mut wb2 = sheetcore::xlsx::load(&sorted_path).unwrap();
    sheetcore::structural::apply_structural_wb(
        &mut wb2,
        0,
        &sheetcore::structural::Structural::InsertRows { at: 1, n: 3 },
    );
    let moved_path = dir.path().join("moved_media.xlsx");
    sheetcore::xlsx::save_atomic(&moved_path, &wb2).unwrap();
    assert_eq!(resolve_cell_vm_media_bytes(&moved_path, "A1").as_deref(), Some(PNG_1X1_GREEN));
    assert_eq!(resolve_cell_vm_media_bytes(&moved_path, "A2"), None);
    assert_eq!(resolve_cell_vm_media_bytes(&moved_path, "A5").as_deref(), Some(PNG_1X1_RED));
    assert_eq!(resolve_cell_vm_media_bytes(&moved_path, "A6").as_deref(), Some(PNG_1X1_BLUE));
}

#[test]
fn h14_detached_save_and_olap_metadata_only_never_fabricate_rich_data_or_alias_vm() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("place_in_cell_src.xlsx");
    write_place_in_cell_xlsx(&src);

    // 1. Detached save (`source = None`, e.g. missing base package / collab guest) without modern errors
    //    must not emit empty richData/metadata or dangling vm.
    let loaded = sheetcore::xlsx::load(&src).unwrap();
    assert!(!loaded.sheets[0].rich_vm.is_empty());
    let mut wb = Workbook::new_blank();
    wb.sheets = loaded.sheets;
    let detached_plain = dir.path().join("detached_plain.xlsx");
    sheetcore::xlsx::save_atomic(&detached_plain, &wb).unwrap();
    {
        let zip = zip::ZipArchive::new(std::fs::File::open(&detached_plain).unwrap()).unwrap();
        let names: Vec<String> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
        assert!(
            !names.iter().any(|n| n.contains("richData") || n.ends_with("metadata.xml")),
            "detached save must not fabricate empty richData/metadata parts: {names:?}"
        );
    }
    assert!(
        sheet_vm_map(&detached_plain).is_empty(),
        "detached save without metadata backing must not stamp dangling vm"
    );

    // 2. Detached save WITH a modern `#CALC!` error must only stamp vm on `#CALC!` and never alias stale Place-in-Cell vm=1.
    wb.sheets[0].set(
        0,
        4,
        Cell {
            value: Value::Error(sheetcore::formula::ErrKind::Calc),
            formula: None,
        },
    );
    let detached_calc = dir.path().join("detached_calc.xlsx");
    sheetcore::xlsx::save_atomic(&detached_calc, &wb).unwrap();
    let vms = sheet_vm_map(&detached_calc);
    assert_eq!(vms.len(), 1, "only the #CALC! cell should carry vm: {vms:?}");
    assert_eq!(vms.get("E1"), Some(&1), "{vms:?}");
    assert_eq!(vms.get("A1"), None, "stale Place-in-Cell vm=1 must not alias #CALC!: {vms:?}");
    let reloaded_calc = sheetcore::xlsx::load(&detached_calc).unwrap();
    assert_eq!(
        reloaded_calc.sheets[0].value(0, 4),
        Value::Error(sheetcore::formula::ErrKind::Calc)
    );
    assert_eq!(
        reloaded_calc.sheets[0].value(0, 0),
        Value::Error(sheetcore::formula::ErrKind::Value),
        "A1 must not become #CALC! via aliased vm"
    );

    // 3. OLAP / `metadata.xml`-only workbook (`vm="1"`, NO `xl/richData/`): saving must not fabricate empty richData parts.
    let olap_src = dir.path().join("olap_meta_only.xlsx");
    {
        let mut owb = Workbook::new_blank();
        owb.sheets[0].set(0, 0, Cell { value: Value::Number(42.0), formula: None });
        owb.sheets[0].set(0, 1, Cell { value: Value::text("keep"), formula: None });
        sheetcore::xlsx::save_atomic(&olap_src, &owb).unwrap();

        let sheet_xml = read_part_str(&olap_src, "xl/worksheets/sheet1.xml")
            .replace(r#"<c r="A1""#, r#"<c r="A1" vm="1""#);
        let olap_meta = concat!(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
            r#"<metadata xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#,
            r#"<metadataTypes count="1"><metadataType name="XLMDX" minSupportedVersion="120000" copy="1" pasteAll="1" pasteValues="1" merge="1" splitFirst="1" rowColShift="1" clearFormats="1" clearComments="1" assign="1" coerce="1"/></metadataTypes>"#,
            r#"<valueMetadata count="1"><bk><rc t="1" v="0"/></bk></valueMetadata>"#,
            r#"</metadata>"#,
        );
        let wb_rels = read_part_str(&olap_src, "xl/_rels/workbook.xml.rels").replace(
            "</Relationships>",
            r#"<Relationship Id="rIdMeta99" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/sheetMetadata" Target="metadata.xml"/></Relationships>"#,
        );
        let ct = read_part_str(&olap_src, "[Content_Types].xml").replace(
            "</Types>",
            r#"<Override PartName="/xl/metadata.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheetMetadata+xml"/></Types>"#,
        );
        sheetcore::fixups::write_parts(
            &olap_src,
            &[
                ("xl/worksheets/sheet1.xml".into(), sheet_xml.into_bytes()),
                ("xl/metadata.xml".into(), olap_meta.as_bytes().to_vec()),
                ("xl/_rels/workbook.xml.rels".into(), wb_rels.into_bytes()),
                ("[Content_Types].xml".into(), ct.into_bytes()),
            ],
        )
        .unwrap();
    }
    let mut olap_wb = sheetcore::xlsx::load(&olap_src).unwrap();
    assert_eq!(olap_wb.sheets[0].rich_vm.get(&CellRef::new(0, 0)), Some(&1));
    olap_wb.sheets[0].set(0, 1, Cell { value: Value::text("edited"), formula: None });
    let olap_out = dir.path().join("olap_meta_only_saved.xlsx");
    sheetcore::xlsx::save_atomic(&olap_out, &olap_wb).unwrap();
    {
        let zip = zip::ZipArchive::new(std::fs::File::open(&olap_out).unwrap()).unwrap();
        let names: Vec<String> = zip.file_names().map(|n| n.unwrap().into_owned()).collect();
        assert!(
            !names.iter().any(|n| n.contains("richData")),
            "OLAP metadata-only workbook must not gain empty richData parts: {names:?}"
        );
    }
    assert!(
        !read_part_str(&olap_out, "xl/_rels/workbook.xml.rels").contains("richData"),
        "workbook.xml.rels must not gain richData rels"
    );
    assert!(
        !read_part_str(&olap_out, "[Content_Types].xml").contains("richData"),
        "[Content_Types].xml must not gain richData overrides"
    );
}

#[test]
fn h15_pic_write_relative_target_case_insensitive_content_types_mime_and_rid_collision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pic_write_h15.xlsx");

    let mut wb = Workbook::new_blank();
    wb.sheets[0].textboxes.push(TextBox {
        id: 2,
        name: "贴图形状".into(),
        ..Default::default()
    });
    wb.sheets[0].textboxes_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    // Put a shape fill referencing `rIdPic1` in drawing1.xml and uppercase `PNG` in [Content_Types].xml,
    // plus move a retained image into a nested media directory `xl/media/sub/logo.svg`.
    let draw_part = find_drawing_part(&path);
    let draw_rels = format!(
        "{}/_rels/{}.rels",
        draw_part.rsplit_once('/').unwrap().0,
        draw_part.rsplit_once('/').unwrap().1
    );
    let draw_xml = read_part_str(&path, &draw_part).replace(
        "<a:noFill/>",
        r#"<a:blipFill><a:blip r:embed="rIdPic1"/><a:stretch><a:fillRect/></a:stretch></a:blipFill>"#,
    );
    let rels_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rIdPic1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/shape_bg.png"/>"#,
        r#"</Relationships>"#,
    );
    let ct_xml = read_part_str(&path, "[Content_Types].xml").replace(
        "</Types>",
        r#"<Default Extension="PNG" ContentType="image/png"/></Types>"#,
    );
    let nested_svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"/>".to_vec();
    let nested_emf = b"emf-bytes".to_vec();
    sheetcore::fixups::write_parts(
        &path,
        &[
            ("xl/media/shape_bg.png".into(), PNG_1X1.to_vec()),
            ("xl/media/sub/logo.svg".into(), nested_svg),
            ("xl/media/sub/vector.emf".into(), nested_emf),
            (draw_part.clone(), draw_xml.into_bytes()),
            (draw_rels.clone(), rels_xml.as_bytes().to_vec()),
            ("[Content_Types].xml".into(), ct_xml.into_bytes()),
        ],
    )
    .unwrap();

    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    // Add one in-memory PNG picture (must NOT duplicate uppercase PNG default, must NOT collide with rIdPic1)
    // and two disk-backed nested media pictures (SVG + EMF) to verify relative_to + MIME mapping.
    loaded.sheets[0].pictures.push(Picture {
        rect: (0, 0, 2, 2),
        part: sheetcore::pic_write::memory_part(PNG_1X1, "png"),
        data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "新PNG".into(),
        ..Default::default()
    });
    loaded.sheets[0].pictures.push(Picture {
        rect: (3, 0, 5, 2),
        part: "xl/media/sub/logo.svg".into(),
        data: None,
        ext: "svg".into(),
        name: "矢量SVG".into(),
        ..Default::default()
    });
    loaded.sheets[0].pictures.push(Picture {
        rect: (6, 0, 8, 2),
        part: "xl/media/sub/vector.emf".into(),
        data: None,
        ext: "emf".into(),
        name: "矢量EMF".into(),
        ..Default::default()
    });
    loaded.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &loaded).unwrap();

    // Verify drawing1.xml.rels: unique IDs, rIdPic1 preserved for shape_bg, nested targets accurate.
    let saved_rels = read_part_str(&path, &draw_rels);
    let rdoc = roxmltree::Document::parse(&saved_rels).unwrap();
    let mut ids = std::collections::HashSet::new();
    let mut targets = Vec::new();
    for n in rdoc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
    {
        let id = n.attribute("Id").unwrap().to_string();
        assert!(ids.insert(id.clone()), "duplicate relationship Id={id} in {saved_rels}");
        targets.push((id, n.attribute("Target").unwrap().to_string()));
    }
    assert!(targets.iter().any(|(id, t)| id == "rIdPic1" && t == "../media/shape_bg.png"), "{targets:?}");
    assert!(targets.iter().any(|(_, t)| t == "../media/sub/logo.svg"), "nested target lost: {targets:?}");
    assert!(targets.iter().any(|(_, t)| t == "../media/sub/vector.emf"), "nested target lost: {targets:?}");

    // Verify [Content_Types].xml: case-insensitive PNG dedupe + accurate SVG/EMF MIME types.
    let saved_ct = read_part_str(&path, "[Content_Types].xml");
    let cdoc = roxmltree::Document::parse(&saved_ct).unwrap();
    let png_defaults = cdoc
        .descendants()
        .filter(|n| {
            n.is_element()
                && n.tag_name().name() == "Default"
                && n.attribute("Extension").is_some_and(|e| e.eq_ignore_ascii_case("png"))
        })
        .count();
    assert_eq!(png_defaults, 1, "must not emit duplicate png/PNG Default: {saved_ct}");
    let svg_ct = cdoc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "Default" && n.attribute("Extension") == Some("svg"))
        .and_then(|n| n.attribute("ContentType"));
    let emf_ct = cdoc
        .descendants()
        .find(|n| n.is_element() && n.tag_name().name() == "Default" && n.attribute("Extension") == Some("emf"))
        .and_then(|n| n.attribute("ContentType"));
    assert_eq!(svg_ct, Some("image/svg+xml"));
    assert_eq!(emf_ct, Some("image/x-emf"));
}

#[test]
fn h16_tx_delete_canvas_objects_hydrates_lazy_picture_for_delete_slim_save_undo_resave() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lazy_pic_delete.xlsx");

    let mut wb = Workbook::new_blank();
    let part = sheetcore::pic_write::memory_part(PNG_1X1, "png");
    wb.sheets[0].pictures.push(Picture {
        rect: (0, 0, 2, 2),
        part: part.clone(),
        data: Some(std::sync::Arc::new(PNG_1X1.to_vec())),
        ext: "png".into(),
        name: "待删图".into(),
        ..Default::default()
    });
    wb.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    // Reload: picture is lazy (data == None).
    let mut wb = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(wb.sheets[0].pictures.len(), 1);
    assert!(wb.sheets[0].pictures[0].data.is_none());

    // Delete via WorkbookTx::execute(TxIntent::DeleteCanvasObjects) -> Undo before snapshot MUST hydrate bytes!
    let commit = sheetcore::tx::WorkbookTx::execute(
        &mut wb,
        sheetcore::tx::TxIntent::DeleteCanvasObjects {
            sheet: 0,
            charts: Vec::new(),
            pictures: vec![0],
            shapes: Vec::new(),
        },
        (0, 0, 0),
    )
    .unwrap();
    assert!(wb.sheets[0].pictures.is_empty());
    let mut undo = sheetcore::undo::UndoStack::new();
    undo.push_tx(commit);

    // Slim & Save after deletion (prunes unreferenced media part from the saved package!).
    wb.save_compaction.media = true;
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let after_del_parts = sheetcore::fixups::parts(&path);
    assert!(
        !after_del_parts.contains(&part),
        "deleted picture's media part should be pruned on save: {after_del_parts:?}"
    );

    // Undo deletion -> restored picture must carry hydrated bytes and save cleanly!
    undo.undo_workbook(&mut wb, |_, _, _, _| true).unwrap();
    assert_eq!(wb.sheets[0].pictures.len(), 1);
    assert_eq!(
        wb.sheets[0].pictures[0].data.as_deref().map(Vec::as_slice),
        Some(PNG_1X1),
        "undone lazy picture must retain hydrated bytes"
    );
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();
    let reopened = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(reopened.sheets[0].pictures.len(), 1);
    assert_eq!(
        reopened.read_picture_bytes(&reopened.sheets[0].pictures[0]).as_deref(),
        Some(PNG_1X1)
    );
}

#[test]
fn m5_ecma376_av_lst_guide_names_flowdata_empty_and_star_adj_scale() {
    // 1. bentConnector3 / curvedConnector3 / snip2SameRect must emit `adj1`, not `adj`.
    for (kind, expected_prst) in [
        (ShapeKind::ElbowConnector, "bentConnector3"),
        (ShapeKind::ElbowArrowConnector, "bentConnector3"),
        (ShapeKind::CurvedConnector, "curvedConnector3"),
        (ShapeKind::SnipSameSideRect, "snip2SameRect"),
    ] {
        let (ha, ta) = kind.default_arrows();
        let (a1, _) = kind.default_adjs();
        let tb = TextBox {
            kind,
            head_arrow: ha,
            tail_arrow: ta,
            adj1: a1,
            ..Default::default()
        };
        let xml = sheetcore::textbox::new_drawing_xml(std::slice::from_ref(&tb));
        assert!(xml.contains(&format!("prst=\"{expected_prst}\"")), "{xml}");
        assert!(
            xml.contains(r#"<a:gd name="adj1" "#),
            "{kind:?} ({expected_prst}) must use guide name adj1: {xml}"
        );
        assert!(!xml.contains(r#"<a:gd name="adj" "#), "{kind:?} must not emit name=\"adj\": {xml}");
        let back = sheetcore::textbox::parse_drawing(&xml);
        assert_eq!(back[0].kind, kind);
        assert!((back[0].adj1.unwrap() - a1.unwrap()).abs() < 0.001);
    }

    // 2. flowChartInputOutput (`FlowData`) must emit empty `<a:avLst/>`.
    assert!(!ShapeKind::FlowData.capabilities().supports_adj1);
    let flow = TextBox {
        kind: ShapeKind::FlowData,
        adj1: Some(0.22),
        ..Default::default()
    };
    let flow_xml = sheetcore::textbox::new_drawing_xml(std::slice::from_ref(&flow));
    assert!(
        flow_xml.contains(r#"<a:prstGeom prst="flowChartInputOutput"><a:avLst/></a:prstGeom>"#),
        "{flow_xml}"
    );

    // 3. Stars write 0.5x adj in OOXML and scale 2.0x back on read.
    for (kind, inner_ratio, expected_ooxml_val) in [
        (ShapeKind::Star4, 0.34_f32, 17000),
        (ShapeKind::Star5, 0.382_f32, 19100),
        (ShapeKind::Star6, 0.52_f32, 26000),
        (ShapeKind::Star8, 0.58_f32, 29000),
    ] {
        let star = TextBox {
            kind,
            adj1: Some(inner_ratio),
            ..Default::default()
        };
        let xml = sheetcore::textbox::new_drawing_xml(std::slice::from_ref(&star));
        assert!(
            xml.contains(&format!(r#"<a:gd name="adj" fmla="val {expected_ooxml_val}"/>"#)),
            "{kind:?} expected half-scale val {expected_ooxml_val}: {xml}"
        );
        let back = sheetcore::textbox::parse_drawing(&xml).remove(0);
        assert_eq!(back.kind, kind);
        assert!(
            (back.adj1.unwrap() - inner_ratio).abs() < 0.0005,
            "{kind:?} roundtrip mismatch: {:?}",
            back.adj1
        );
        assert!(
            back.imported_guides.is_none(),
            "{kind:?} standard OOXML star adj must not trigger imported_guides"
        );
    }

    // Excel's canonical star5 default `val 19098` reads as ~0.38196 and rewrites `val 19098`.
    let excel_star5 = format!(
        r#"<?xml version="1.0"?><xdr:wsDr {DRAW_NS}><xdr:twoCellAnchor>
<xdr:from><xdr:col>0</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>0</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:from>
<xdr:to><xdr:col>2</xdr:col><xdr:colOff>0</xdr:colOff><xdr:row>2</xdr:row><xdr:rowOff>0</xdr:rowOff></xdr:to>
<xdr:sp><xdr:nvSpPr><xdr:cNvPr id="2" name="星"/><xdr:cNvSpPr/></xdr:nvSpPr>
<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></a:xfrm><a:prstGeom prst="star5"><a:avLst><a:gd name="adj" fmla="val 19098"/></a:avLst></a:prstGeom></xdr:spPr>
<xdr:txBody><a:bodyPr/><a:lstStyle/><a:p/></xdr:txBody></xdr:sp><xdr:clientData/></xdr:twoCellAnchor></xdr:wsDr>"#
    );
    let parsed_star5 = sheetcore::textbox::parse_drawing(&excel_star5).remove(0);
    assert!((parsed_star5.adj1.unwrap() - 0.38196).abs() < 0.0001);
    assert!(parsed_star5.imported_guides.is_none());
    assert!(
        sheetcore::textbox::new_drawing_xml(&[parsed_star5])
            .contains(r#"<a:gd name="adj" fmla="val 19098"/>"#)
    );
}

#[test]
fn m6_pic_unprefixed_off_absolute_anchor_cnvpr_name_and_non_self_closing_rels() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("m6_pic_variants.xlsx");

    let wb = Workbook::new_blank();
    sheetcore::xlsx::save_atomic(&path, &wb).unwrap();

    // Build a custom drawing containing:
    // 1. Unprefixed <twoCellAnchor> with <from>/<to> offsets and cNvPr/@name
    // 2. <xdr:absoluteAnchor> with <xdr:pos>/<xdr:ext> and cNvPr/@name
    // And write non-self-closing <Relationship ...></Relationship> in BOTH sheet1.xml.rels and drawing1.xml.rels!
    let drawing_xml = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<wsDr xmlns="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:xdr="http://schemas.openxmlformats.org/drawingml/2006/spreadsheetDrawing" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">"#,
        r#"<twoCellAnchor>"#,
        r#"<from><col>1</col><colOff>12345</colOff><row>2</row><rowOff>67890</rowOff></from>"#,
        r#"<to><col>3</col><colOff>11111</colOff><row>5</row><rowOff>22222</rowOff></to>"#,
        r#"<pic><nvPicPr><cNvPr id="5" name="无前缀标志"/><cNvPicPr/></nvPicPr>"#,
        r#"<blipFill><a:blip r:embed="rId1"/><a:stretch><a:fillRect/></a:stretch></blipFill>"#,
        r#"<spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="0" cy="0"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></spPr></pic><clientData/></twoCellAnchor>"#,
        r#"<xdr:absoluteAnchor>"#,
        r#"<xdr:pos x="990600" y="209550"/><xdr:ext cx="1981200" cy="419100"/>"#,
        r#"<xdr:pic><xdr:nvPicPr><xdr:cNvPr id="6" name="绝对定位图"/><xdr:cNvPicPr/></xdr:nvPicPr>"#,
        r#"<xdr:blipFill><a:blip r:embed="rId2"/><a:stretch><a:fillRect/></a:stretch></xdr:blipFill>"#,
        r#"<xdr:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1981200" cy="419100"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></xdr:spPr></xdr:pic><xdr:clientData/></xdr:absoluteAnchor>"#,
        r#"</wsDr>"#,
    );
    let draw_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/img1.png"></Relationship>"#,
        r#"<Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/img2.png"></Relationship>"#,
        r#"</Relationships>"#,
    );
    let sheet_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rIdDraw1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/drawing" Target="../drawings/drawing1.xml"></Relationship>"#,
        r#"</Relationships>"#,
    );
    let sheet_xml = read_part_str(&path, "xl/worksheets/sheet1.xml").replace(
        "</worksheet>",
        r#"<drawing xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" r:id="rIdDraw1"/></worksheet>"#,
    );
    let ct_xml = read_part_str(&path, "[Content_Types].xml").replace(
        "</Types>",
        concat!(
            r#"<Default Extension="png" ContentType="image/png"/>"#,
            r#"<Override PartName="/xl/drawings/drawing1.xml" ContentType="application/vnd.openxmlformats-officedocument.drawing+xml"/>"#,
            "</Types>",
        ),
    );
    sheetcore::fixups::write_parts(
        &path,
        &[
            ("xl/media/img1.png".into(), PNG_1X1.to_vec()),
            ("xl/media/img2.png".into(), PNG_1X1.to_vec()),
            ("xl/drawings/drawing1.xml".into(), drawing_xml.as_bytes().to_vec()),
            ("xl/drawings/_rels/drawing1.xml.rels".into(), draw_rels.as_bytes().to_vec()),
            ("xl/worksheets/_rels/sheet1.xml.rels".into(), sheet_rels.as_bytes().to_vec()),
            ("xl/worksheets/sheet1.xml".into(), sheet_xml.into_bytes()),
            ("[Content_Types].xml".into(), ct_xml.into_bytes()),
        ],
    )
    .unwrap();

    // Load via xlsx::load -> both pictures must be loaded with accurate offsets, rects, and names!
    let mut loaded = sheetcore::xlsx::load(&path).unwrap();
    assert_eq!(loaded.sheets[0].pictures.len(), 2, "must load unprefixed twoCellAnchor and absoluteAnchor");
    let p0 = &loaded.sheets[0].pictures[0];
    assert_eq!(p0.rect, (2, 1, 5, 3));
    assert_eq!(p0.off, [12345, 67890, 11111, 22222], "unprefixed off_of must parse colOff/rowOff");
    assert_eq!(p0.name, "无前缀标志", "cNvPr/@name must be parsed");

    let p1 = &loaded.sheets[0].pictures[1];
    assert_eq!(
        p1.placement,
        sheetcore::pic::PicturePlacement::Absolute {
            x_emu: 990600,
            y_emu: 209550,
            width_emu: 1981200,
            height_emu: 419100,
        },
        "absoluteAnchor pos/ext EMUs must be preserved verbatim"
    );
    assert_eq!(
        p1.rect,
        (1, 1, 3, 4),
        "absoluteAnchor pos/ext must reconcile against actual sheet col/row sizes"
    );
    assert_eq!(p1.name, "绝对定位图", "absoluteAnchor cNvPr/@name must be parsed");

    // Verify fixups::fix_drawing_rels also handles non-self-closing </Relationship> without corrupting rels.
    let broken_copy = dir.path().join("broken_rels.xlsx");
    std::fs::copy(&path, &broken_copy).unwrap();
    let broken_rels = concat!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>"#,
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">"#,
        r#"<Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="../media/wrong.png"></Relationship>"#,
        r#"</Relationships>"#,
    );
    sheetcore::fixups::write_parts(
        &broken_copy,
        &[("xl/drawings/_rels/drawing1.xml.rels".into(), broken_rels.as_bytes().to_vec())],
    )
    .unwrap();
    let fixed = sheetcore::fixups::fix_drawing_rels(&broken_copy, &path).unwrap();
    assert!(!fixed.is_empty());
    let repaired_rels = read_part_str(&broken_copy, "xl/drawings/_rels/drawing1.xml.rels");
    let rdoc = roxmltree::Document::parse(&repaired_rels).expect("repaired rels must be valid XML");
    let rel_map: std::collections::HashMap<_, _> = rdoc
        .descendants()
        .filter(|n| n.is_element() && n.tag_name().name() == "Relationship")
        .map(|n| (n.attribute("Id").unwrap(), n.attribute("Target").unwrap()))
        .collect();
    assert_eq!(rel_map.get("rId1"), Some(&"../media/img1.png"));
    assert_eq!(rel_map.get("rId2"), Some(&"../media/img2.png"));

    // Untouched save of absoluteAnchor preserves <xdr:absoluteAnchor> verbatim.
    loaded.sheets[0].pictures_dirty = true;
    sheetcore::xlsx::save_atomic(&path, &loaded).unwrap();
    let saved_draw = read_part_str(&path, "xl/drawings/drawing1.xml");
    assert!(saved_draw.contains("<xdr:absoluteAnchor>"), "untouched absoluteAnchor must be preserved");
    let _ = std::io::sink().write(&[]);
}
