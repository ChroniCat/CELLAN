#![cfg(test)]
use super::*;

#[test]
fn m5p2c_q_1293_imported_group_flips_compose_down_to_label_positions() {
    fn sh(id: u32, t: &str) -> TextBox {
        TextBox {
            id,
            name: format!("S{id}"),
            kind: ShapeKind::Rect,
            text: t.into(),
            from: (0, 0, id, 0),
            to: (3, 0, id + 4, 0),
            ..Default::default()
        }
    }
    fn head(xml: &str) -> (&str, &str, &str) {
        let i = xml.find("<xdr:twoCellAnchor").unwrap();
        let j = xml.find("</xdr:twoCellAnchor>").unwrap() + "</xdr:twoCellAnchor>".len();
        (&xml[..i], &xml[i..j], &xml[j..])
    }
    let seed = crate::textbox::new_drawing_xml(&[sh(6, "Other")]);
    let (p, a, e) = head(&seed);
    let frm = &a[..a.find("<xdr:sp ").unwrap()];
    let end = &a[a.find("<xdr:clientData").unwrap()..];
    let item = |id: u32, v: u32, t: &str| {
        format!(
            r#"<xdr:sp><xdr:nvSpPr><xdr:cNvPr id="{id}" name="S{id}"/><xdr:cNvSpPr/></xdr:nvSpPr><xdr:spPr><a:xfrm><a:off x="{v}" y="{v}"/><a:ext cx="30" cy="30"/></a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom><a:solidFill><a:srgbClr val="0055FF"/></a:solidFill></xdr:spPr><xdr:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>{t}</a:t></a:r></a:p></xdr:txBody></xdr:sp>"#
        )
    };
    let ab = item(2, 0, "Left25") + &item(3, 70, "Right71");
    for (i, flip) in ["", r#"flipH="1""#, r#"flipV="1""#, r#"flipH="1" flipV="1""#]
        .into_iter()
        .enumerate()
    {
        let xml = format!(
            r#"{p}{frm}<xdr:grpSp><xdr:nvGrpSpPr><xdr:cNvPr id="1" name="Group"/><xdr:cNvGrpSpPr/></xdr:nvGrpSpPr><xdr:grpSpPr><a:xfrm {flip}><a:off x="0" y="0"/><a:ext cx="100" cy="100"/><a:chOff x="0" y="0"/><a:chExt cx="100" cy="100"/></a:xfrm></xdr:grpSpPr>{ab}</xdr:grpSp>{end}{e}"#
        );
        for nested in [false, true] {
            let data = if nested {
                let inner = format!(
                    r#"<xdr:grpSp><xdr:grpSpPr><a:xfrm flipH="1"><a:off x="0" y="0"/><a:ext cx="100" cy="100"/><a:chOff x="0" y="0"/><a:chExt cx="100" cy="100"/></a:xfrm></xdr:grpSpPr>{ab}</xdr:grpSp>"#
                );
                xml.replace(&ab, &inner)
            } else {
                xml.clone()
            };
            let shapes = parse_display_shapes_with_theme(&data, &[]);
            assert_eq!(shapes.len(), 2);
            for (index, t) in ["Left25", "Right71"].into_iter().enumerate() {
                let d = shapes.iter().find(|s| s.text == t).unwrap();
                let [x, y, x1, y1] = d.sub_rect.unwrap();
                let flipped_x = (i & 1 == 1) ^ nested;
                let flipped_y = i & 2 == 2;
                assert_eq!(x > 0.5, (index == 1) ^ flipped_x, "{t} {flip} {nested}");
                assert_eq!(y > 0.5, (index == 1) ^ flipped_y, "{t} {flip} {nested}");
                assert!((x1 - x - 0.3).abs() < 0.0001 && (y1 - y - 0.3).abs() < 0.0001);
            }
        }
    }
}
